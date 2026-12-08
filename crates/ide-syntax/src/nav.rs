use crate::{
    advance_highlight_state, extract_structure_symbols, highlight_line_with_state, HighlightSpan,
    HighlightState, MarkupSection, SymbolKind, TokenKind,
};
use ide_core::LanguageId;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolAccessKind {
    Bare,
    MemberDot,
    PathScope,
    TypeContext,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolUsageContext {
    pub symbol: String,
    pub start_col: usize,
    pub end_col: usize,
    pub qualifier: Option<String>,
    pub access_kind: SymbolAccessKind,
    pub is_call: bool,
    pub is_macro: bool,
    pub enclosing_type: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SymbolDefKind {
    Function,
    Method,
    Struct,
    Enum,
    Trait,
    Class,
    Interface,
    Constant,
    TypeAlias,
    Module,
    Field,
    Variant,
    Macro,
    Variable,
    Parameter,
}

impl SymbolDefKind {
    pub fn icon_badge(&self) -> &'static str {
        match self {
            Self::Function => "ƒ",
            Self::Method => "m",
            Self::Struct => "S",
            Self::Enum => "E",
            Self::Trait => "T",
            Self::Class => "C",
            Self::Interface => "I",
            Self::Constant => "K",
            Self::TypeAlias => "t",
            Self::Module => "M",
            Self::Field => "f",
            Self::Variant => "V",
            Self::Macro => "!",
            Self::Variable => "v",
            Self::Parameter => "p",
        }
    }

    pub fn display_label(&self) -> &'static str {
        match self {
            Self::Function => "fn",
            Self::Method => "method",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Constant => "const",
            Self::TypeAlias => "type",
            Self::Module => "mod",
            Self::Field => "field",
            Self::Variant => "variant",
            Self::Macro => "macro",
            Self::Variable => "var",
            Self::Parameter => "param",
        }
    }

    pub fn is_type_like(&self) -> bool {
        matches!(
            self,
            Self::Struct | Self::Enum | Self::Trait | Self::Class | Self::Interface | Self::TypeAlias
        )
    }

    pub fn is_callable(&self) -> bool {
        matches!(self, Self::Function | Self::Method | Self::Macro)
    }

    pub fn is_member(&self) -> bool {
        matches!(self, Self::Method | Self::Field | Self::Variant | Self::Constant)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolDefinition {
    pub name: String,
    pub kind: SymbolDefKind,
    pub container: Option<String>,
    pub line_0: usize,
    pub col_0: usize,
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolReferenceHit {
    pub line_0: usize,
    pub col_0: usize,
    pub end_col_0: usize,
    pub line_preview: String,
    pub line_spans: Vec<HighlightSpan>,
    pub match_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EsImportBinding {
    pub local_name: String,
    pub exported_name: Option<String>,
    pub is_default: bool,
    pub is_namespace: bool,
    pub specifier: String,
    pub line_0: usize,
    pub col_0: usize,
}

/// 将 `kebab-case` / `snake_case` 转为 `PascalCase`（如 `user-card` -> `UserCard`）
pub fn kebab_to_pascal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for part in s.split(['-', '_']) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

/// 将 `kebab-case` 转为 `camelCase`（如 `model-value` -> `modelValue`）
fn kebab_to_camel(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (idx, part) in s.split('-').enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            out.push_str(part);
        } else {
            let mut chars = part.chars();
            if let Some(first) = chars.next() {
                out.extend(first.to_uppercase());
                out.push_str(chars.as_str());
            }
        }
    }
    out
}

/// 将多词 `PascalCase` / `camelCase` 转为 `kebab-case`（如 `UserCard` -> `Some("user-card")`，`modelValue` -> `Some("model-value")`）
pub fn pascal_to_kebab(s: &str) -> Option<String> {
    if s.is_empty() || s.contains('-') {
        return None;
    }
    let mut out = String::with_capacity(s.len() + 4);
    let mut has_dash = false;
    for (idx, ch) in s.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if idx > 0 {
                out.push('-');
                has_dash = true;
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    if has_dash {
        Some(out)
    } else {
        None
    }
}

/// 根据 SFC 文件路径推导默认组件名（如 `UserCard.vue` / `user-card.vue` / `UserCard/index.vue` -> `UserCard`）
pub fn component_name_from_path(path: &Path) -> Option<String> {
    let lang = LanguageId::from_path(path);
    if !lang.is_component_sfc() {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    let raw = if stem.eq_ignore_ascii_case("index") {
        path.parent()?.file_name()?.to_str()?
    } else {
        stem
    };
    let clean = raw.trim();
    if clean.is_empty() {
        return None;
    }
    let name = if clean.contains('-') || clean.contains('_') {
        kebab_to_pascal(clean)
    } else {
        let mut chars = clean.chars();
        let first = chars.next()?;
        let mut s = String::with_capacity(clean.len());
        s.extend(first.to_uppercase());
        s.push_str(chars.as_str());
        s
    };
    if name.chars().next().is_some_and(is_ident_start)
        && name.chars().all(is_ident_char)
    {
        Some(name)
    } else {
        None
    }
}

/// 裁剪语法高亮 span 列表首尾空白，供引用/声明弹窗单行代码预览直接渲染
pub fn trim_highlight_spans(spans: Vec<HighlightSpan>) -> Vec<HighlightSpan> {
    let mut out: Vec<HighlightSpan> = Vec::with_capacity(spans.len());
    let mut started = false;
    for sp in spans {
        if !started {
            let trimmed = sp.text.trim_start();
            if trimmed.is_empty() {
                continue;
            }
            started = true;
            out.push(HighlightSpan {
                text: trimmed.to_string(),
                kind: sp.kind,
            });
        } else {
            out.push(sp);
        }
    }
    while let Some(last) = out.last_mut() {
        let trimmed = last.text.trim_end();
        if trimmed.is_empty() {
            out.pop();
        } else {
            if trimmed.len() != last.text.len() {
                last.text = trimmed.to_string();
            }
            break;
        }
    }
    out
}

/// 在完整源码上下文中对指定行执行精确跨行状态语法高亮（支持 Vue/Svelte/Astro `<script>`/`<template>`/`<style>` 分区），返回裁剪首尾空白后的 spans
pub fn highlight_line_in_source(
    source: &str,
    lang: LanguageId,
    line_0: usize,
) -> Vec<HighlightSpan> {
    let mut state = HighlightState::default();
    let mut target_line: Option<&str> = None;
    for (idx, line) in source.lines().enumerate() {
        if idx == line_0 {
            target_line = Some(line);
            break;
        }
        advance_highlight_state(line, lang, &mut state);
    }
    let Some(line) = target_line else {
        return Vec::new();
    };
    let spans = highlight_line_with_state(line, lang, &mut state);
    trim_highlight_spans(spans)
}

/// 单遍扫描源码并批量高亮多行目标行号（避免多引用文件 O(N*L) 重复扫描）
pub fn highlight_lines_in_source(
    source: &str,
    lang: LanguageId,
    target_lines: &[usize],
) -> std::collections::HashMap<usize, (String, Vec<HighlightSpan>)> {
    let mut out = std::collections::HashMap::new();
    if target_lines.is_empty() {
        return out;
    }
    let mut sorted: Vec<usize> = target_lines.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let max_line = *sorted.last().unwrap_or(&0);
    let mut next_pos = 0usize;
    let mut state = HighlightState::default();

    for (idx, line) in source.lines().enumerate() {
        if idx > max_line || next_pos >= sorted.len() {
            break;
        }
        if idx == sorted[next_pos] {
            let spans = highlight_line_with_state(line, lang, &mut state);
            out.insert(idx, (line.to_string(), trim_highlight_spans(spans)));
            next_pos += 1;
        } else {
            advance_highlight_state(line, lang, &mut state);
        }
    }
    out
}

/// 当仅持有单行预览文本（无整文件上下文）时，智能推断有效语法高亮语言（例如 Vue/Svelte/Astro 的 `<script>` 行自动以 TypeScript 高亮）
pub fn highlight_code_snippet_for_lang(snippet: &str, lang: LanguageId) -> Vec<HighlightSpan> {
    let trimmed = snippet.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let effective_lang = if lang.is_sfc_or_html() {
        let looks_like_markup = trimmed.starts_with('<')
            || trimmed.starts_with("<!--")
            || trimmed.contains("{{")
            || trimmed.starts_with("{#")
            || trimmed.starts_with("{:")
            || trimmed.starts_with("{/")
            || trimmed.starts_with("</");
        if looks_like_markup {
            lang
        } else {
            LanguageId::TypeScript
        }
    } else {
        lang
    };
    let mut st = HighlightState::default();
    trim_highlight_spans(highlight_line_with_state(trimmed, effective_lang, &mut st))
}

#[inline]
fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[inline]
fn is_ident_start(c: char) -> bool {
    c.is_alphabetic() || c == '_'
}

fn is_non_navigable_word(word: &str, lang: LanguageId) -> bool {
    if word.is_empty() || word.chars().all(|c| c.is_ascii_digit() || c == '_') {
        return true;
    }
    match lang {
        LanguageId::Rust => matches!(
            word,
            "fn" | "let"
                | "mut"
                | "pub"
                | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "use"
                | "mod"
                | "match"
                | "if"
                | "else"
                | "for"
                | "while"
                | "loop"
                | "return"
                | "async"
                | "await"
                | "where"
                | "const"
                | "static"
                | "type"
                | "self"
                | "super"
                | "crate"
                | "true"
                | "false"
                | "in"
                | "as"
                | "ref"
                | "move"
                | "unsafe"
                | "dyn"
                | "extern"
                | "break"
                | "continue"
                | "box"
                | "yield"
        ),
        LanguageId::TypeScript
        | LanguageId::JavaScript
        | LanguageId::Vue
        | LanguageId::Svelte
        | LanguageId::Astro => matches!(
            word,
            "function"
                | "const"
                | "let"
                | "var"
                | "interface"
                | "type"
                | "class"
                | "extends"
                | "implements"
                | "import"
                | "export"
                | "from"
                | "return"
                | "if"
                | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "default"
                | "break"
                | "continue"
                | "async"
                | "await"
                | "new"
                | "try"
                | "catch"
                | "finally"
                | "throw"
                | "true"
                | "false"
                | "null"
                | "undefined"
                | "this"
                | "super"
                | "void"
                | "typeof"
                | "in"
                | "of"
                | "as"
                | "public"
                | "private"
                | "protected"
                | "readonly"
                | "static"
        ),
        LanguageId::Python => matches!(
            word,
            "def"
                | "class"
                | "return"
                | "if"
                | "elif"
                | "else"
                | "for"
                | "while"
                | "in"
                | "not"
                | "and"
                | "or"
                | "is"
                | "None"
                | "True"
                | "False"
                | "import"
                | "from"
                | "as"
                | "with"
                | "try"
                | "except"
                | "finally"
                | "raise"
                | "pass"
                | "break"
                | "continue"
                | "lambda"
                | "yield"
                | "async"
                | "await"
                | "self"
                | "cls"
        ),
        LanguageId::Go => matches!(
            word,
            "func"
                | "package"
                | "import"
                | "var"
                | "const"
                | "type"
                | "struct"
                | "interface"
                | "return"
                | "if"
                | "else"
                | "for"
                | "range"
                | "switch"
                | "case"
                | "default"
                | "go"
                | "defer"
                | "select"
                | "chan"
                | "map"
                | "break"
                | "continue"
                | "true"
                | "false"
                | "nil"
        ),
        LanguageId::Java | LanguageId::Kotlin | LanguageId::CSharp | LanguageId::Dart => matches!(
            word,
            "class"
                | "interface"
                | "enum"
                | "extends"
                | "implements"
                | "public"
                | "private"
                | "protected"
                | "static"
                | "final"
                | "void"
                | "return"
                | "if"
                | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "default"
                | "new"
                | "this"
                | "super"
                | "try"
                | "catch"
                | "finally"
                | "throw"
                | "throws"
                | "import"
                | "package"
                | "true"
                | "false"
                | "null"
                | "fun"
                | "val"
                | "var"
                | "override"
                | "async"
                | "await"
        ),
        LanguageId::C | LanguageId::Cpp => matches!(
            word,
            "if" | "else"
                | "for"
                | "while"
                | "do"
                | "switch"
                | "case"
                | "default"
                | "return"
                | "break"
                | "continue"
                | "struct"
                | "class"
                | "enum"
                | "union"
                | "typedef"
                | "const"
                | "static"
                | "extern"
                | "inline"
                | "void"
                | "public"
                | "private"
                | "protected"
                | "virtual"
                | "override"
                | "namespace"
                | "using"
                | "template"
                | "typename"
                | "auto"
                | "true"
                | "false"
                | "nullptr"
                | "NULL"
                | "this"
                | "sizeof"
        ),
        _ => false,
    }
}

fn is_builtin_template_directive_word(word: &str) -> bool {
    matches!(
        word,
        "v" | "if"
            | "else"
            | "for"
            | "show"
            | "model"
            | "bind"
            | "on"
            | "slot"
            | "html"
            | "text"
            | "pre"
            | "once"
            | "cloak"
            | "memo"
            | "class"
            | "style"
            | "key"
            | "ref"
            | "is"
            | "ngIf"
            | "ngFor"
            | "ngSwitch"
            | "ngModel"
            | "ngClass"
            | "ngStyle"
            | "click"
            | "input"
            | "change"
            | "submit"
            | "keydown"
            | "keyup"
            | "focus"
            | "blur"
            | "prevent"
            | "stop"
            | "self"
            | "capture"
            | "passive"
            | "trim"
            | "number"
            | "lazy"
            | "client"
            | "load"
            | "idle"
            | "visible"
    )
}

/// 检测光标是否位于 ES/框架模块导入路径字符串上（如 `import UserCard from './UserCard.vue'` 或 `import('./Foo.vue')`），
/// 返回 `(module_specifier, start_col_0, end_col_0)`。
pub fn import_specifier_at_line_col(
    line: &str,
    col_0: usize,
    lang: LanguageId,
) -> Option<(String, usize, usize)> {
    if !matches!(
        lang,
        LanguageId::TypeScript
            | LanguageId::JavaScript
            | LanguageId::Vue
            | LanguageId::Svelte
            | LanguageId::Astro
            | LanguageId::Html
    ) {
        return None;
    }
    let trimmed = line.trim_start();
    let looks_like_import = trimmed.starts_with("import ")
        || trimmed.starts_with("import{")
        || trimmed.starts_with("export ")
        || trimmed.contains(" from ")
        || trimmed.contains("import(")
        || trimmed.contains("require(");
    if !looks_like_import {
        return None;
    }

    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let q = chars[i];
        if q == '\'' || q == '"' {
            let start = i + 1;
            let mut j = start;
            while j < chars.len() && chars[j] != q {
                if chars[j] == '\\' {
                    j += 2;
                    continue;
                }
                j += 1;
            }
            if j < chars.len() && chars[j] == q {
                if col_0 >= start && col_0 < j {
                    let spec: String = chars[start..j].iter().collect();
                    let spec_t = spec.trim();
                    if !spec_t.is_empty()
                        && (spec_t.starts_with('.')
                            || spec_t.starts_with('@')
                            || spec_t.starts_with('~')
                            || spec_t.starts_with('#')
                            || spec_t.starts_with('/'))
                    {
                        return Some((spec_t.to_string(), start, j));
                    }
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    None
}

/// 检查单行给定列位置是否指向可跳转的代码符号（排除关键字、注释、字符串与数字字面量）。
/// 返回 `(symbol_name, start_col_0, end_col_0, token_kind)`。
pub fn navigable_symbol_at_line_col(
    line: &str,
    col_0: usize,
    lang: LanguageId,
    mut state_before_line: HighlightState,
) -> Option<(String, usize, usize, TokenKind)> {
    if line.is_empty() {
        return None;
    }
    let in_markup_template =
        lang.is_sfc_or_html() && state_before_line.section == MarkupSection::Markup;
    let spans = highlight_line_with_state(line, lang, &mut state_before_line);
    let mut cur_col = 0usize;
    let mut span_ranges: Vec<(usize, usize, TokenKind, &str)> = Vec::with_capacity(spans.len());
    for sp in &spans {
        let len = sp.text.chars().count();
        span_ranges.push((cur_col, cur_col + len, sp.kind, sp.text.as_str()));
        cur_col += len;
    }
    if cur_col == 0 {
        return None;
    }

    let find_at = |probe: usize| -> Option<(String, usize, usize, TokenKind)> {
        let (s_start, s_end, kind, text) = span_ranges
            .iter()
            .copied()
            .find(|(s, e, _, _)| probe >= *s && probe < *e)?;

        // Vue 组件名声明 `name: 'UserCard'` / `defineOptions({ name: 'UserCard' })` 允许点击字符串内组件名查找全项目用法
        if kind == TokenKind::String
            && matches!(
                lang,
                LanguageId::Vue
                    | LanguageId::Svelte
                    | LanguageId::Astro
                    | LanguageId::TypeScript
                    | LanguageId::JavaScript
            )
            && text.len() >= 3
        {
            let inner = text.trim_matches(['\'', '"']).trim();
            if !inner.is_empty()
                && inner.chars().next().is_some_and(is_ident_start)
                && inner.chars().all(is_ident_char)
            {
                let prefix_str: String = line.chars().take(s_start).collect();
                let before_trimmed = prefix_str.trim_end();
                if before_trimmed.ends_with("name:") || before_trimmed.ends_with("name :") {
                    return Some((inner.to_string(), s_start + 1, s_end.saturating_sub(1), TokenKind::Type));
                }
            }
            return None;
        }

        if matches!(
            kind,
            TokenKind::Keyword | TokenKind::Comment | TokenKind::String | TokenKind::Number
        ) {
            return None;
        }

        // Vue / Svelte / Astro / HTML 模板中的 kebab-case 组件标签（如 `<user-card>` -> `UserCard`）
        if in_markup_template
            && kind == TokenKind::Type
            && text.contains('-')
            && !text.starts_with("transition")
            && !text.starts_with("keep-alive")
            && !text.starts_with("svelte:")
        {
            let pascal = kebab_to_pascal(text);
            if !pascal.is_empty() && pascal.chars().next().is_some_and(is_ident_start) {
                return Some((pascal, s_start, s_end, kind));
            }
        }

        // Vue / Svelte / Astro / Angular 模板指令属性（过滤内置指令 `v-if`/`v-for`，保留 `:user-id`/`@select` 等组件 prop/event）
        if in_markup_template && kind == TokenKind::MacroOrDecorator {
            if text.starts_with("v-")
                || text.starts_with("on:")
                || text.starts_with("bind:")
                || text.starts_with("class:")
                || text.starts_with("style:")
                || text.starts_with("use:")
                || text.starts_with("transition:")
                || text.starts_with("client:")
                || text.starts_with('*')
            {
                return None;
            }
            if let Some(stripped) = text
                .strip_prefix(':')
                .or_else(|| text.strip_prefix('@'))
                .or_else(|| text.strip_prefix('#'))
            {
                let base = stripped.split('.').next().unwrap_or(stripped).trim();
                if base.is_empty() || is_builtin_template_directive_word(base) {
                    return None;
                }
                let canonical = if base.contains('-') {
                    kebab_to_camel(base)
                } else {
                    base.to_string()
                };
                if canonical.chars().next().is_some_and(is_ident_start)
                    && !is_non_navigable_word(&canonical, lang)
                {
                    let base_len = base.chars().count();
                    return Some((canonical, s_start + 1, s_start + 1 + base_len, kind));
                }
                return None;
            }
        }

        let chars: Vec<char> = text.chars().collect();
        let rel = probe - s_start;
        if rel >= chars.len() || !is_ident_char(chars[rel]) {
            return None;
        }
        let mut ws = rel;
        while ws > 0 && is_ident_char(chars[ws - 1]) {
            ws -= 1;
        }
        let mut we = rel + 1;
        while we < chars.len() && is_ident_char(chars[we]) {
            we += 1;
        }
        let word: String = chars[ws..we].iter().collect();
        if !word.chars().next().is_some_and(is_ident_start) || is_non_navigable_word(&word, lang) {
            return None;
        }
        Some((word, s_start + ws, s_start + we, kind))
    };

    find_at(col_0).or_else(|| {
        if col_0 > 0 {
            find_at(col_0 - 1)
        } else {
            None
        }
    })
}

/// 分析光标处符号的调用/成员/路径/类型上下文与所在外层类型（`impl Foo` / `class Foo`）。
pub fn analyze_symbol_usage_context(
    source: &str,
    lang: LanguageId,
    line_0: usize,
    col_0: usize,
) -> Option<SymbolUsageContext> {
    let lines: Vec<&str> = source.lines().collect();
    let _line = *lines.get(line_0)?;
    let mut state = HighlightState::default();
    let scan_start = if line_0 > 4000 { line_0 - 4000 } else { 0 };
    for l in &lines[scan_start..line_0] {
        advance_highlight_state(l, lang, &mut state);
    }
    analyze_symbol_usage_context_with_state(&lines, lang, line_0, col_0, state)
}

pub fn analyze_symbol_usage_context_with_state(
    lines: &[&str],
    lang: LanguageId,
    line_0: usize,
    col_0: usize,
    state_before_line: HighlightState,
) -> Option<SymbolUsageContext> {
    let line = *lines.get(line_0)?;
    let (symbol, start_col, end_col, _kind) =
        navigable_symbol_at_line_col(line, col_0, lang, state_before_line)?;

    let chars: Vec<char> = line.chars().collect();
    let enclosing_type = find_enclosing_type_name(lines, lang, line_0);

    // Inspect preceding non-whitespace tokens
    let mut prev_idx = start_col;
    while prev_idx > 0 && chars[prev_idx - 1].is_whitespace() {
        prev_idx -= 1;
    }

    let mut access_kind = SymbolAccessKind::Bare;
    let mut qualifier: Option<String> = None;

    if prev_idx >= 2 && chars[prev_idx - 1] == ':' && chars[prev_idx - 2] == ':' {
        access_kind = SymbolAccessKind::PathScope;
        qualifier = extract_ident_before(&chars, prev_idx - 2);
        if qualifier.as_deref() == Some("Self") {
            qualifier = enclosing_type.clone();
        }
    } else if prev_idx >= 1 && chars[prev_idx - 1] == '.' {
        access_kind = SymbolAccessKind::MemberDot;
        let q = extract_ident_before(&chars, prev_idx - 1);
        if matches!(q.as_deref(), Some("self" | "this")) {
            qualifier = enclosing_type.clone();
        } else {
            qualifier = q;
        }
    } else if prev_idx >= 2 && chars[prev_idx - 2] == '-' && chars[prev_idx - 1] == '>' {
        access_kind = SymbolAccessKind::TypeContext;
    } else if prev_idx >= 1 && matches!(chars[prev_idx - 1], ':' | '<') {
        access_kind = SymbolAccessKind::TypeContext;
    } else if let Some(prev_word) = extract_ident_before(&chars, prev_idx) {
        if matches!(
            prev_word.as_str(),
            "impl" | "as" | "extends" | "implements" | "new" | "dyn"
        ) {
            access_kind = SymbolAccessKind::TypeContext;
        }
    }

    // Inspect following non-whitespace tokens
    let mut next_idx = end_col;
    while next_idx < chars.len() && chars[next_idx].is_whitespace() {
        next_idx += 1;
    }
    let is_macro = next_idx < chars.len() && chars[next_idx] == '!';
    let is_call = (next_idx < chars.len() && chars[next_idx] == '(')
        || (next_idx + 2 < chars.len()
            && chars[next_idx] == ':'
            && chars[next_idx + 1] == ':'
            && chars[next_idx + 2] == '<');

    Some(SymbolUsageContext {
        symbol,
        start_col,
        end_col,
        qualifier,
        access_kind,
        is_call,
        is_macro,
        enclosing_type,
    })
}

fn extract_ident_before(chars: &[char], mut idx: usize) -> Option<String> {
    while idx > 0 && chars[idx - 1].is_whitespace() {
        idx -= 1;
    }
    if idx == 0 {
        return None;
    }
    // Skip simple generic arguments like `Foo<T>` -> `Foo`
    if chars[idx - 1] == '>' {
        let mut depth = 0i32;
        while idx > 0 {
            idx -= 1;
            match chars[idx] {
                '>' => depth += 1,
                '<' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        while idx > 0 && chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
    }
    let end = idx;
    while idx > 0 && is_ident_char(chars[idx - 1]) {
        idx -= 1;
    }
    if idx < end {
        let word: String = chars[idx..end].iter().collect();
        if word.chars().next().is_some_and(is_ident_start) {
            return Some(word);
        }
    }
    None
}

fn count_code_braces(line: &str, lang: LanguageId) -> (i32, i32) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut opens = 0i32;
    let mut closes = 0i32;
    let allow_backtick = matches!(
        lang,
        LanguageId::TypeScript
            | LanguageId::JavaScript
            | LanguageId::Vue
            | LanguageId::Svelte
            | LanguageId::Astro
            | LanguageId::Go
    );
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' && lang != LanguageId::Python {
            break;
        }
        if b == b'#' && lang == LanguageId::Python {
            break;
        }
        if b == b'"' || (b == b'`' && allow_backtick) {
            let q = b;
            i += 1;
            while i < bytes.len() {
                if q != b'`' && bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    break;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        if b == b'\'' && lang != LanguageId::Rust {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\'' {
                    break;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        if b == b'{' {
            opens += 1;
        } else if b == b'}' {
            closes += 1;
        }
        i += 1;
    }
    (opens, closes)
}

fn parse_rust_impl_target(trimmed: &str) -> Option<String> {
    let rest = trimmed.strip_prefix("impl")?.trim_start();
    // Skip optional generic params `<...>`
    let after_gen = if rest.starts_with('<') {
        skip_balanced_angles(rest)
    } else {
        rest
    }
    .trim_start();
    // If `impl Trait for Type`, pick `Type` after ` for `
    let target_part = if let Some(for_pos) = after_gen.find(" for ") {
        after_gen[for_pos + 5..].trim_start()
    } else {
        after_gen
    };
    let head = target_part
        .split(['<', '{', ' ', '\t', ';'])
        .next()?
        .trim();
    let last_seg = head.rsplit("::").next().unwrap_or(head).trim();
    if !last_seg.is_empty() && last_seg.chars().next().is_some_and(is_ident_start) {
        Some(last_seg.to_string())
    } else {
        None
    }
}

fn skip_balanced_angles(s: &str) -> &str {
    let mut depth = 0i32;
    for (idx, ch) in s.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    return &s[idx + 1..];
                }
            }
            _ => {}
        }
    }
    s
}

fn find_enclosing_type_name(lines: &[&str], lang: LanguageId, line_0: usize) -> Option<String> {
    if lang == LanguageId::Python {
        let cur_line = *lines.get(line_0)?;
        let cur_indent = cur_line.len() - cur_line.trim_start().len();
        for idx in (0..line_0).rev() {
            let raw = lines[idx];
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = raw.len() - raw.trim_start().len();
            if indent < cur_indent {
                if let Some(rest) = trimmed.strip_prefix("class ") {
                    let name = rest.split(['(', ':']).next().unwrap_or("").trim();
                    if !name.is_empty() {
                        return Some(name.to_string());
                    }
                }
                if indent == 0 {
                    break;
                }
            }
        }
        return None;
    }

    let mut depth_above = 0i32;
    for idx in (0..=line_0).rev() {
        let trimmed = lines[idx].trim();
        let (opens, closes) = count_code_braces(lines[idx], lang);
        if idx < line_0 {
            depth_above += closes - opens;
        }
        if depth_above < 0 || (idx == line_0 && opens > 0) {
            if lang == LanguageId::Rust {
                if let Some(target) = parse_rust_impl_target(trimmed) {
                    return Some(target);
                }
                if let Some((_, name)) = parse_rust_type_decl(trimmed) {
                    return Some(name);
                }
            } else if let Some(name) = parse_class_or_interface_name(trimmed, lang) {
                return Some(name);
            }
        }
    }
    None
}

fn strip_rust_visibility(trimmed: &str) -> &str {
    let mut s = trimmed;
    if let Some(rest) = s.strip_prefix("pub") {
        if rest.starts_with('(') {
            if let Some(close) = rest.find(')') {
                s = rest[close + 1..].trim_start();
            }
        } else if rest.starts_with(' ') || rest.starts_with('\t') {
            s = rest.trim_start();
        }
    }
    loop {
        if let Some(r) = s
            .strip_prefix("async ")
            .or_else(|| s.strip_prefix("unsafe "))
            .or_else(|| s.strip_prefix("const "))
            .or_else(|| s.strip_prefix("default "))
        {
            s = r.trim_start();
        } else if let Some(r) = s.strip_prefix("extern ") {
            let r = r.trim_start();
            if let Some(after_q) = r.strip_prefix('"') {
                if let Some(end_q) = after_q.find('"') {
                    s = after_q[end_q + 1..].trim_start();
                    continue;
                }
            }
            s = r;
        } else {
            break;
        }
    }
    s
}

fn parse_rust_type_decl(trimmed: &str) -> Option<(SymbolDefKind, String)> {
    let rest = strip_rust_visibility(trimmed);
    let (kind, after) = if let Some(r) = rest.strip_prefix("struct ") {
        (SymbolDefKind::Struct, r)
    } else if let Some(r) = rest.strip_prefix("enum ") {
        (SymbolDefKind::Enum, r)
    } else if let Some(r) = rest.strip_prefix("trait ") {
        (SymbolDefKind::Trait, r)
    } else {
        return None;
    };
    let name = after
        .trim_start()
        .split(['{', '(', '<', ';', ':', ' '])
        .next()?
        .trim();
    if !name.is_empty() && name.chars().next().is_some_and(is_ident_start) {
        Some((kind, name.to_string()))
    } else {
        None
    }
}

fn parse_class_or_interface_name(trimmed: &str, lang: LanguageId) -> Option<String> {
    let prefixes: &[&str] = match lang {
        LanguageId::TypeScript | LanguageId::JavaScript | LanguageId::Vue | LanguageId::Svelte | LanguageId::Astro => &[
            "export default class ",
            "export abstract class ",
            "export class ",
            "abstract class ",
            "class ",
            "export interface ",
            "interface ",
        ],
        LanguageId::Java | LanguageId::CSharp | LanguageId::Kotlin | LanguageId::Dart => &[
            "public final class ",
            "public abstract class ",
            "public class ",
            "private class ",
            "protected class ",
            "internal class ",
            "data class ",
            "sealed class ",
            "abstract class ",
            "class ",
            "public interface ",
            "interface ",
            "public enum ",
            "enum ",
            "public record ",
            "record ",
        ],
        LanguageId::Cpp | LanguageId::C => &["class ", "struct "],
        _ => &[],
    };
    for p in prefixes {
        if let Some(rest) = trimmed.strip_prefix(p) {
            let name = rest
                .trim_start()
                .split(['<', '{', '(', ':', ' '])
                .next()
                .unwrap_or("")
                .trim();
            if !name.is_empty() && name.chars().next().is_some_and(is_ident_start) {
                return Some(name.to_string());
            }
        }
    }
    None
}

fn find_ident_col(raw_line: &str, ident: &str) -> usize {
    if ident.is_empty() || ident.len() > raw_line.len() {
        return 0;
    }
    let mut search_from = 0usize;
    while let Some(rel) = raw_line[search_from..].find(ident) {
        let start = search_from + rel;
        let end = start + ident.len();
        let left_ok = raw_line[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let right_ok = raw_line[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_ident_char(c));
        if left_ok && right_ok {
            return raw_line[..start].chars().count();
        }
        let step = raw_line[start..]
            .chars()
            .next()
            .map(|c| c.len_utf8())
            .unwrap_or(1);
        search_from = start + step;
    }
    raw_line
        .find(ident)
        .map(|b| raw_line[..b].chars().count())
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
struct ContainerFrame {
    kind: ContainerKind,
    name: String,
    body_depth: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerKind {
    Struct,
    Enum,
    Trait,
    Impl,
    Class,
    Interface,
}

fn make_sig_preview(trimmed: &str) -> String {
    let clean = trimmed.trim_end_matches('{').trim();
    let mut chars = clean.chars();
    let mut out: String = chars.by_ref().take(100).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// 提取单个文件内的全部丰富符号声明（顶层函数、方法、结构体/字段、枚举/变体、Trait、类型别名、模块、常量、宏等）。
pub fn extract_file_definitions(source: &str, lang: LanguageId) -> Vec<SymbolDefinition> {
    extract_file_definitions_with_path(source, lang, None)
}

/// 提取单个文件内的全部丰富符号声明；对 Vue / Svelte / Astro 单文件组件同时支持由文件名推导组件声明。
pub fn extract_file_definitions_with_path(
    source: &str,
    lang: LanguageId,
    path: Option<&Path>,
) -> Vec<SymbolDefinition> {
    let mut defs = Vec::new();
    if lang == LanguageId::Rust {
        extract_rust_file_definitions(source, &mut defs);
        return defs;
    }
    if matches!(
        lang,
        LanguageId::TypeScript
            | LanguageId::JavaScript
            | LanguageId::Vue
            | LanguageId::Svelte
            | LanguageId::Astro
            | LanguageId::Html
    ) {
        extract_js_ts_sfc_definitions(source, lang, path, &mut defs);
        return defs;
    }

    // For other languages (Python/Go/Java/Kotlin/C/C++/C#/Dart/etc.), start with structure symbols and enrich.
    let mut brace_depth = 0i32;
    let mut containers: Vec<ContainerFrame> = Vec::new();
    let mut pending_container: Option<(ContainerKind, String)> = None;

    let struct_syms = extract_structure_symbols(source, lang);
    let mut struct_by_line: std::collections::HashMap<usize, Vec<(String, SymbolKind)>> =
        std::collections::HashMap::new();
    for s in struct_syms {
        struct_by_line
            .entry(s.line)
            .or_default()
            .push((s.name, s.kind));
    }

    for (line_idx, raw_line) in source.lines().enumerate() {
        if defs.len() >= MAX_DEFS_PER_FILE {
            break;
        }
        if raw_line.len() > 4096 {
            continue;
        }
        let trimmed = raw_line.trim();
        let (opens, closes) = count_code_braces(raw_line, lang);

        let cur_container = containers.last().cloned();
        if !trimmed.is_empty() && !trimmed.starts_with("//") && !trimmed.starts_with('#') {
            if let Some(items) = struct_by_line.remove(&line_idx) {
                for (name, skind) in items {
                    let clean_name = name.trim_start_matches('#').to_string();
                    let def_kind = match skind {
                        SymbolKind::Function => {
                            if cur_container.is_some() {
                                SymbolDefKind::Method
                            } else {
                                SymbolDefKind::Function
                            }
                        }
                        SymbolKind::Struct => SymbolDefKind::Struct,
                        SymbolKind::Enum => SymbolDefKind::Enum,
                        SymbolKind::Trait => SymbolDefKind::Trait,
                        SymbolKind::Class => SymbolDefKind::Class,
                        SymbolKind::Interface => SymbolDefKind::Interface,
                        SymbolKind::Constant => SymbolDefKind::Constant,
                        SymbolKind::Impl => SymbolDefKind::Struct,
                    };
                    let container_name = if matches!(def_kind, SymbolDefKind::Method) {
                        cur_container.as_ref().map(|c| c.name.clone())
                    } else {
                        None
                    };
                    defs.push(SymbolDefinition {
                        col_0: find_ident_col(raw_line, &clean_name),
                        name: clean_name.clone(),
                        kind: def_kind,
                        container: container_name,
                        line_0: line_idx,
                        signature: make_sig_preview(trimmed),
                    });

                    let ckind = match def_kind {
                        SymbolDefKind::Class => Some(ContainerKind::Class),
                        SymbolDefKind::Interface => Some(ContainerKind::Interface),
                        SymbolDefKind::Struct => Some(ContainerKind::Struct),
                        SymbolDefKind::Enum => Some(ContainerKind::Enum),
                        _ => None,
                    };
                    if let Some(ck) = ckind {
                        pending_container = Some((ck, clean_name));
                    }
                }
            } else if lang == LanguageId::Go && trimmed.starts_with("func (") {
                if let Some(close_recv) = trimmed.find(')') {
                    let recv = &trimmed[6..close_recv];
                    let recv_type = recv
                        .split_whitespace()
                        .last()
                        .unwrap_or("")
                        .trim_start_matches('*');
                    let after = trimmed[close_recv + 1..].trim_start();
                    if let Some((mname, _)) = split_first_ident(after) {
                        defs.push(SymbolDefinition {
                            col_0: find_ident_col(raw_line, mname),
                            name: mname.to_string(),
                            kind: SymbolDefKind::Method,
                            container: if recv_type.is_empty() {
                                None
                            } else {
                                Some(recv_type.to_string())
                            },
                            line_0: line_idx,
                            signature: make_sig_preview(trimmed),
                        });
                    }
                }
            }
        }

        let prev_depth = brace_depth;
        brace_depth += opens - closes;
        if let Some((ck, cname)) = pending_container.take() {
            if opens > 0 && brace_depth > prev_depth {
                containers.push(ContainerFrame {
                    kind: ck,
                    name: cname,
                    body_depth: prev_depth + 1,
                });
            }
        }
        while containers
            .last()
            .is_some_and(|c| brace_depth < c.body_depth)
        {
            containers.pop();
        }
    }

    defs
}

const MAX_DEFS_PER_FILE: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsSectionBlock {
    ClassOrInterface,
    VueProps,
    VueDataReturn,
    VueMethods,
    VueComputed,
    VueSetup,
}

fn push_unique_def(
    defs: &mut Vec<SymbolDefinition>,
    name: String,
    kind: SymbolDefKind,
    container: Option<String>,
    line_0: usize,
    col_0: usize,
    signature: String,
) {
    if defs.len() >= MAX_DEFS_PER_FILE
        || name.is_empty()
        || !name.chars().next().is_some_and(is_ident_start)
        || defs
            .iter()
            .rev()
            .take_while(|d| d.line_0 == line_0)
            .any(|d| d.name == name)
    {
        return;
    }
    defs.push(SymbolDefinition {
        name,
        kind,
        container,
        line_0,
        col_0,
        signature,
    });
}

/// 提取解构绑定中的所有变量名，如 `{ a, b: alias, c = 1 }` -> `["a", "alias", "c"]`，`[count, setCount]` -> `["count", "setCount"]`
fn extract_js_destructured_names(pat: &str) -> Vec<String> {
    let inner = pat
        .trim()
        .trim_start_matches(['{', '['])
        .trim_end_matches(['}', ']'])
        .trim();
    let mut out = Vec::new();
    for seg in inner.split(',') {
        let mut s = seg.trim().trim_start_matches("...").trim();
        if s.is_empty() {
            continue;
        }
        // Strip default value `= ...`
        if let Some((before_eq, _)) = s.split_once('=') {
            s = before_eq.trim();
        }
        // Object alias `orig: alias` -> `alias`
        if let Some((_, alias)) = s.rsplit_once(':') {
            s = alias.trim();
        }
        let s = s.trim_matches(['{', '}', '[', ']']).trim();
        if !s.is_empty()
            && s.chars().next().is_some_and(is_ident_start)
            && s.chars().all(is_ident_char)
            && !is_non_navigable_word(s, LanguageId::TypeScript)
        {
            out.push(s.to_string());
        }
    }
    out
}

/// 专用于 Vue / Svelte / Astro / React (TS/JS/JSX/TSX) / HTML 的符号声明提取器：
/// 严格区分 `<script>`/`<template>`/`<style>` 分区，支持 `<script setup>`、解构、`defineProps`/`defineOptions`、
/// Vue Options API (`props`/`data`/`computed`/`methods`/`name`)、Pinia (`state`/`getters`/`actions`) 与组件文件名声明。
fn extract_js_ts_sfc_definitions(
    source: &str,
    lang: LanguageId,
    path: Option<&Path>,
    defs: &mut Vec<SymbolDefinition>,
) {
    let mut hl_state = HighlightState::default();
    let is_sfc = lang.is_sfc_or_html();
    let mut in_js_block_comment = false;
    let mut first_script_line: Option<usize> = None;
    let mut brace_depth = 0i32;
    let mut blocks: Vec<(JsSectionBlock, Option<String>, i32)> = Vec::new();
    let mut pending_block: Option<(JsSectionBlock, Option<String>)> = None;
    let mut in_data_fn_depth: Option<i32> = None;
    let mut in_multiline_destructure = false;
    let mut in_define_props_angle = false;
    let mut in_define_props_obj_depth: Option<i32> = None;

    for (line_idx, raw_line) in source.lines().enumerate() {
        if defs.len() >= MAX_DEFS_PER_FILE {
            break;
        }
        if raw_line.len() > 4096 {
            continue;
        }

        if is_sfc {
            let section_before = hl_state.section;
            advance_highlight_state(raw_line, lang, &mut hl_state);
            let in_script_now = matches!(
                section_before,
                MarkupSection::ScriptTs | MarkupSection::ScriptJs | MarkupSection::AstroFrontmatter
            );
            let entered_script_on_this_line = !in_script_now
                && matches!(
                    hl_state.section,
                    MarkupSection::ScriptTs
                        | MarkupSection::ScriptJs
                        | MarkupSection::AstroFrontmatter
                );
            if entered_script_on_this_line && first_script_line.is_none() {
                first_script_line = Some(line_idx);
            }
            if !in_script_now {
                continue;
            }
            // Closing `</script>` or Astro `---` resets script-local state
            if !matches!(
                hl_state.section,
                MarkupSection::ScriptTs | MarkupSection::ScriptJs | MarkupSection::AstroFrontmatter
            ) {
                brace_depth = 0;
                blocks.clear();
                pending_block = None;
                in_data_fn_depth = None;
                in_multiline_destructure = false;
                in_define_props_angle = false;
                in_define_props_obj_depth = None;
                continue;
            }
        }

        let trimmed = raw_line.trim();
        if !is_sfc {
            if in_js_block_comment {
                if trimmed.contains("*/") {
                    in_js_block_comment = false;
                }
                continue;
            }
            if trimmed.starts_with("/*") {
                if !trimmed.contains("*/") {
                    in_js_block_comment = true;
                }
                continue;
            }
        }
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
        {
            continue;
        }

        let (opens, closes) = count_code_braces(raw_line, LanguageId::TypeScript);
        let sig = make_sig_preview(trimmed);

        // Multi-line destructuring continuation: `const {\n  foo,\n  bar,\n} = storeToRefs(...)`
        if in_multiline_destructure {
            let before_close = trimmed.split(['}', ']']).next().unwrap_or(trimmed);
            for ident in extract_js_destructured_names(before_close) {
                push_unique_def(
                    defs,
                    ident.clone(),
                    SymbolDefKind::Variable,
                    None,
                    line_idx,
                    find_ident_col(raw_line, &ident),
                    sig.clone(),
                );
            }
            if trimmed.contains('}') || trimmed.contains(']') {
                in_multiline_destructure = false;
            }
            brace_depth += opens - closes;
            continue;
        }

        // Multi-line `defineProps<{ ... }>()` body
        if in_define_props_angle {
            if let Some((pname, sep)) = split_first_ident(trimmed) {
                let s = sep.trim_start();
                if (s.starts_with(':') || s.starts_with("?:"))
                    && !is_non_navigable_word(pname, LanguageId::TypeScript)
                {
                    push_unique_def(
                        defs,
                        pname.to_string(),
                        SymbolDefKind::Field,
                        Some("props".to_string()),
                        line_idx,
                        find_ident_col(raw_line, pname),
                        sig.clone(),
                    );
                }
            }
            if trimmed.contains("}>") || trimmed.contains(">(") {
                in_define_props_angle = false;
            }
            brace_depth += opens - closes;
            continue;
        }

        // Single-line `defineOptions({ name: 'UserCard' })` or Vue Options `name: 'UserCard'`
        if let Some(name_pos) = trimmed.find("name:") {
            let after_name = trimmed[name_pos + 5..].trim_start();
            let q = after_name.chars().next();
            if matches!(q, Some('\'') | Some('"')) {
                let quote = q.unwrap();
                if let Some(end_q) = after_name[1..].find(quote) {
                    let comp_name = after_name[1..1 + end_q].trim();
                    if !comp_name.is_empty()
                        && comp_name.chars().next().is_some_and(is_ident_start)
                        && comp_name.chars().all(is_ident_char)
                    {
                        push_unique_def(
                            defs,
                            comp_name.to_string(),
                            SymbolDefKind::Class,
                            None,
                            line_idx,
                            find_ident_col(raw_line, comp_name),
                            sig.clone(),
                        );
                    }
                }
            }
        }

        // Vue 3 `defineProps<{ ... }>()` / `defineProps({ ... })` / `defineProps(['a', 'b'])`
        if trimmed.contains("defineProps") {
            if let Some(lt) = trimmed.find("defineProps<") {
                let after_lt = &trimmed[lt + "defineProps<".len()..];
                if let Some(ob) = after_lt.find('{') {
                    let body = &after_lt[ob + 1..];
                    if let Some(cb) = body.find('}') {
                        // Single-line `defineProps<{ title: string; count?: number }>()`
                        for part in body[..cb].split([';', ',']) {
                            if let Some((pname, sep)) = split_first_ident(part.trim()) {
                                let s = sep.trim_start();
                                if (s.starts_with(':') || s.starts_with("?:"))
                                    && !is_non_navigable_word(pname, LanguageId::TypeScript)
                                {
                                    push_unique_def(
                                        defs,
                                        pname.to_string(),
                                        SymbolDefKind::Field,
                                        Some("props".to_string()),
                                        line_idx,
                                        find_ident_col(raw_line, pname),
                                        sig.clone(),
                                    );
                                }
                            }
                        }
                    } else {
                        in_define_props_angle = true;
                    }
                }
            } else if let Some(arr_pos) = trimmed.find("defineProps([") {
                let after = &trimmed[arr_pos + "defineProps([".len()..];
                let slice = after.split(']').next().unwrap_or(after);
                for item in slice.split(',') {
                    let clean = item.trim().trim_matches(['\'', '"']).trim();
                    if !clean.is_empty() && clean.chars().all(is_ident_char) {
                        push_unique_def(
                            defs,
                            clean.to_string(),
                            SymbolDefKind::Field,
                            Some("props".to_string()),
                            line_idx,
                            find_ident_col(raw_line, clean),
                            sig.clone(),
                        );
                    }
                }
            } else if trimmed.contains("defineProps({") {
                if let Some(ob) = trimmed.find("defineProps({") {
                    let body = &trimmed[ob + "defineProps({".len()..];
                    if let Some(cb) = body.find('}') {
                        for part in body[..cb].split(',') {
                            if let Some((pname, sep)) = split_first_ident(part.trim()) {
                                if sep.trim_start().starts_with(':')
                                    && !is_non_navigable_word(pname, LanguageId::TypeScript)
                                {
                                    push_unique_def(
                                        defs,
                                        pname.to_string(),
                                        SymbolDefKind::Field,
                                        Some("props".to_string()),
                                        line_idx,
                                        find_ident_col(raw_line, pname),
                                        sig.clone(),
                                    );
                                }
                            }
                        }
                    } else {
                        in_define_props_obj_depth = Some(brace_depth + opens - closes);
                    }
                }
            }
        }

        // Standard top-level / nested declarations
        let active_block = blocks.last().cloned();
        let mut handled_decl = false;

        if let Some(rest) = trimmed
            .strip_prefix("export default async function ")
            .or_else(|| trimmed.strip_prefix("export default function "))
            .or_else(|| trimmed.strip_prefix("export async function "))
            .or_else(|| trimmed.strip_prefix("export function "))
            .or_else(|| trimmed.strip_prefix("async function "))
            .or_else(|| trimmed.strip_prefix("function "))
        {
            if let Some((name, _)) = split_first_ident(rest.trim_start()) {
                push_unique_def(
                    defs,
                    name.to_string(),
                    SymbolDefKind::Function,
                    None,
                    line_idx,
                    find_ident_col(raw_line, name),
                    sig.clone(),
                );
                handled_decl = true;
            }
        } else if let Some(rest) = trimmed
            .strip_prefix("export default abstract class ")
            .or_else(|| trimmed.strip_prefix("export default class "))
            .or_else(|| trimmed.strip_prefix("export abstract class "))
            .or_else(|| trimmed.strip_prefix("export class "))
            .or_else(|| trimmed.strip_prefix("abstract class "))
            .or_else(|| trimmed.strip_prefix("class "))
        {
            if let Some((name, _)) = split_first_ident(rest.trim_start()) {
                push_unique_def(
                    defs,
                    name.to_string(),
                    SymbolDefKind::Class,
                    None,
                    line_idx,
                    find_ident_col(raw_line, name),
                    sig.clone(),
                );
                pending_block = Some((JsSectionBlock::ClassOrInterface, Some(name.to_string())));
                handled_decl = true;
            }
        } else if let Some(rest) = trimmed
            .strip_prefix("export interface ")
            .or_else(|| trimmed.strip_prefix("interface "))
        {
            if let Some((name, _)) = split_first_ident(rest.trim_start()) {
                push_unique_def(
                    defs,
                    name.to_string(),
                    SymbolDefKind::Interface,
                    None,
                    line_idx,
                    find_ident_col(raw_line, name),
                    sig.clone(),
                );
                pending_block = Some((JsSectionBlock::ClassOrInterface, Some(name.to_string())));
                handled_decl = true;
            }
        } else if let Some(rest) = trimmed
            .strip_prefix("export type ")
            .or_else(|| trimmed.strip_prefix("type "))
        {
            if let Some((name, _)) = split_first_ident(rest.trim_start()) {
                push_unique_def(
                    defs,
                    name.to_string(),
                    SymbolDefKind::TypeAlias,
                    None,
                    line_idx,
                    find_ident_col(raw_line, name),
                    sig.clone(),
                );
                handled_decl = true;
            }
        } else if let Some(rest) = trimmed
            .strip_prefix("export const enum ")
            .or_else(|| trimmed.strip_prefix("export enum "))
            .or_else(|| trimmed.strip_prefix("const enum "))
            .or_else(|| trimmed.strip_prefix("enum "))
        {
            if let Some((name, _)) = split_first_ident(rest.trim_start()) {
                push_unique_def(
                    defs,
                    name.to_string(),
                    SymbolDefKind::Enum,
                    None,
                    line_idx,
                    find_ident_col(raw_line, name),
                    sig.clone(),
                );
                handled_decl = true;
            }
        } else if (brace_depth == 0
            || trimmed.starts_with("export ")
            || active_block
                .as_ref()
                .is_some_and(|(bk, _, bd)| *bk == JsSectionBlock::VueSetup && brace_depth == *bd))
            && (trimmed.starts_with("export const ")
                || trimmed.starts_with("export let ")
                || trimmed.starts_with("export var ")
                || trimmed.starts_with("const ")
                || trimmed.starts_with("let ")
                || trimmed.starts_with("var "))
        {
            let rest = trimmed
                .strip_prefix("export const ")
                .or_else(|| trimmed.strip_prefix("export let "))
                .or_else(|| trimmed.strip_prefix("export var "))
                .or_else(|| trimmed.strip_prefix("const "))
                .or_else(|| trimmed.strip_prefix("let "))
                .or_else(|| trimmed.strip_prefix("var "))
                .unwrap_or("");
            let rest_t = rest.trim_start();
            if rest_t.starts_with('{') || rest_t.starts_with('[') {
                // Destructuring declaration: `const { a, b } = ...` or `const [x, setX] = useState(0)`
                let open_ch = rest_t.chars().next().unwrap();
                let close_ch = if open_ch == '{' { '}' } else { ']' };
                if let Some(close_pos) = rest_t.find(close_ch) {
                    let pat = &rest_t[..=close_pos];
                    for ident in extract_js_destructured_names(pat) {
                        push_unique_def(
                            defs,
                            ident.clone(),
                            SymbolDefKind::Variable,
                            None,
                            line_idx,
                            find_ident_col(raw_line, &ident),
                            sig.clone(),
                        );
                    }
                } else {
                    for ident in extract_js_destructured_names(&rest_t[1..]) {
                        push_unique_def(
                            defs,
                            ident.clone(),
                            SymbolDefKind::Variable,
                            None,
                            line_idx,
                            find_ident_col(raw_line, &ident),
                            sig.clone(),
                        );
                    }
                    in_multiline_destructure = true;
                }
                handled_decl = true;
            } else if let Some((name, after_name)) = split_first_ident(rest_t) {
                if !is_non_navigable_word(name, LanguageId::TypeScript) {
                    let rhs_is_fn = after_name
                        .split_once('=')
                        .is_some_and(|(_, rhs)| {
                            let rt = rhs.trim();
                            rt.contains("=>")
                                || rt.starts_with("function")
                                || rt.starts_with("async (")
                                || rt.starts_with("async(")
                        });
                    let kind = if rhs_is_fn {
                        SymbolDefKind::Function
                    } else if trimmed.starts_with("const ") || trimmed.starts_with("export const ") {
                        SymbolDefKind::Constant
                    } else {
                        SymbolDefKind::Variable
                    };
                    push_unique_def(
                        defs,
                        name.to_string(),
                        kind,
                        None,
                        line_idx,
                        find_ident_col(raw_line, name),
                        sig.clone(),
                    );
                    handled_decl = true;
                }
            }
        }

        // Vue Options API / Pinia / Class / Interface / defineProps({ ... }) members
        if !handled_decl {
            // Track Vue Options API / Pinia section headers (`props: {`, `methods: {`, `computed: {`, `data() {`, `state: () => ({`, `actions: {`, `getters: {`)
            if trimmed.starts_with("props:") && trimmed.contains('{') {
                pending_block = Some((JsSectionBlock::VueProps, Some("props".to_string())));
            } else if trimmed.starts_with("props:") && trimmed.contains('[') {
                if let Some(lb) = trimmed.find('[') {
                    let slice = trimmed[lb + 1..].split(']').next().unwrap_or("");
                    for item in slice.split(',') {
                        let clean = item.trim().trim_matches(['\'', '"']).trim();
                        if !clean.is_empty() && clean.chars().all(is_ident_char) {
                            push_unique_def(
                                defs,
                                clean.to_string(),
                                SymbolDefKind::Field,
                                Some("props".to_string()),
                                line_idx,
                                find_ident_col(raw_line, clean),
                                sig.clone(),
                            );
                        }
                    }
                }
            } else if (trimmed.starts_with("methods:") || trimmed.starts_with("actions:"))
                && trimmed.contains('{')
            {
                pending_block = Some((JsSectionBlock::VueMethods, None));
            } else if (trimmed.starts_with("computed:") || trimmed.starts_with("getters:"))
                && trimmed.contains('{')
            {
                pending_block = Some((JsSectionBlock::VueComputed, None));
            } else if (trimmed.starts_with("setup(") || trimmed.starts_with("async setup("))
                && trimmed.contains('{')
            {
                pending_block = Some((JsSectionBlock::VueSetup, None));
            } else if trimmed.starts_with("data(") || trimmed.starts_with("data:") {
                if trimmed.contains("=> ({") {
                    pending_block = Some((JsSectionBlock::VueDataReturn, Some("data".to_string())));
                } else {
                    in_data_fn_depth = Some(brace_depth + opens - closes);
                }
            } else if trimmed.starts_with("state:") && trimmed.contains('{') {
                if trimmed.contains("=> ({") {
                    pending_block = Some((JsSectionBlock::VueDataReturn, Some("state".to_string())));
                } else {
                    in_data_fn_depth = Some(brace_depth + opens - closes);
                }
            } else if in_data_fn_depth.is_some() && trimmed.starts_with("return {") {
                pending_block = Some((JsSectionBlock::VueDataReturn, Some("data".to_string())));
            } else if let Some(dp_depth) = in_define_props_obj_depth {
                if brace_depth == dp_depth {
                    if let Some((pname, sep)) = split_first_ident(trimmed) {
                        if sep.trim_start().starts_with(':')
                            && !is_non_navigable_word(pname, LanguageId::TypeScript)
                        {
                            push_unique_def(
                                defs,
                                pname.to_string(),
                                SymbolDefKind::Field,
                                Some("props".to_string()),
                                line_idx,
                                find_ident_col(raw_line, pname),
                                sig.clone(),
                            );
                        }
                    }
                }
            } else if let Some((bkind, ref bcontainer, bdepth)) = active_block {
                if brace_depth == bdepth {
                    let clean = trimmed
                        .trim_start_matches("public ")
                        .trim_start_matches("private ")
                        .trim_start_matches("protected ")
                        .trim_start_matches("readonly ")
                        .trim_start_matches("static ")
                        .trim_start_matches("async ")
                        .trim_start();
                    if let Some((lhs, sep_rest)) = split_first_ident(clean) {
                        if !is_non_navigable_word(lhs, LanguageId::TypeScript) {
                            let sep = sep_rest.trim_start();
                            match bkind {
                                JsSectionBlock::ClassOrInterface => {
                                    let dk = if sep.starts_with('(') || sep.starts_with('<') {
                                        Some(SymbolDefKind::Method)
                                    } else if sep.starts_with(':') || sep.starts_with("?:") {
                                        Some(SymbolDefKind::Field)
                                    } else {
                                        None
                                    };
                                    if let Some(dk) = dk {
                                        push_unique_def(
                                            defs,
                                            lhs.to_string(),
                                            dk,
                                            bcontainer.clone(),
                                            line_idx,
                                            find_ident_col(raw_line, lhs),
                                            sig.clone(),
                                        );
                                    }
                                }
                                JsSectionBlock::VueProps | JsSectionBlock::VueDataReturn => {
                                    if sep.starts_with(':') || sep.starts_with(',') || sep.is_empty()
                                    {
                                        push_unique_def(
                                            defs,
                                            lhs.to_string(),
                                            SymbolDefKind::Field,
                                            bcontainer.clone(),
                                            line_idx,
                                            find_ident_col(raw_line, lhs),
                                            sig.clone(),
                                        );
                                    }
                                }
                                JsSectionBlock::VueMethods => {
                                    if sep.starts_with('(')
                                        || (sep.starts_with(':')
                                            && (sep.contains("=>") || sep.contains("function")))
                                    {
                                        push_unique_def(
                                            defs,
                                            lhs.to_string(),
                                            SymbolDefKind::Method,
                                            bcontainer.clone(),
                                            line_idx,
                                            find_ident_col(raw_line, lhs),
                                            sig.clone(),
                                        );
                                    }
                                }
                                JsSectionBlock::VueComputed => {
                                    if sep.starts_with('(') || sep.starts_with(':') {
                                        push_unique_def(
                                            defs,
                                            lhs.to_string(),
                                            if sep.starts_with('(') {
                                                SymbolDefKind::Method
                                            } else {
                                                SymbolDefKind::Field
                                            },
                                            bcontainer.clone(),
                                            line_idx,
                                            find_ident_col(raw_line, lhs),
                                            sig.clone(),
                                        );
                                    }
                                }
                                JsSectionBlock::VueSetup => {}
                            }
                        }
                    }
                }
            }
        }

        let prev_depth = brace_depth;
        brace_depth += opens - closes;
        if let Some((bk, bc)) = pending_block.take() {
            if opens > 0 && brace_depth > prev_depth {
                blocks.push((bk, bc, prev_depth + 1));
            }
        }
        while blocks.last().is_some_and(|(_, _, d)| brace_depth < *d) {
            blocks.pop();
        }
        if in_data_fn_depth.is_some_and(|d| brace_depth < d) {
            in_data_fn_depth = None;
        }
        if in_define_props_obj_depth.is_some_and(|d| brace_depth < d) {
            in_define_props_obj_depth = None;
        }
    }

    // For Vue / Svelte / Astro SFCs, synthesize a component declaration from filename if not already explicitly named
    if lang.is_component_sfc() {
        if let Some(p) = path {
            if let Some(comp_name) = component_name_from_path(p) {
                if !defs
                    .iter()
                    .any(|d| d.name == comp_name && d.kind == SymbolDefKind::Class)
                {
                    let fname = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&comp_name);
                    defs.push(SymbolDefinition {
                        name: comp_name.clone(),
                        kind: SymbolDefKind::Class,
                        container: None,
                        line_0: first_script_line.unwrap_or(0),
                        col_0: 0,
                        signature: format!("<{comp_name} />  ({fname})"),
                    });
                }
            }
        }
    }
}

fn split_first_ident(s: &str) -> Option<(&str, &str)> {
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        if idx == 0 {
            if !is_ident_start(ch) {
                return None;
            }
            end = ch.len_utf8();
        } else if is_ident_char(ch) {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        None
    } else {
        Some((&s[..end], &s[end..]))
    }
}

fn extract_rust_file_definitions(source: &str, defs: &mut Vec<SymbolDefinition>) {
    let mut brace_depth = 0i32;
    let mut containers: Vec<ContainerFrame> = Vec::new();
    let mut pending_container: Option<(ContainerKind, String)> = None;
    let mut in_block_comment = false;

    for (line_idx, raw_line) in source.lines().enumerate() {
        if defs.len() >= MAX_DEFS_PER_FILE {
            break;
        }
        if raw_line.len() > 4096 {
            continue;
        }
        let trimmed = raw_line.trim();
        if in_block_comment {
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("/*") {
            if !trimmed.contains("*/") {
                in_block_comment = true;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
            continue;
        }

        let (opens, closes) = count_code_braces(raw_line, LanguageId::Rust);
        let cur_container = containers.last().cloned();
        let rest = strip_rust_visibility(trimmed);

        if let Some(after_fn) = rest.strip_prefix("fn ") {
            if let Some((name, _)) = split_first_ident(after_fn.trim_start()) {
                let in_type_body = cur_container.as_ref().filter(|c| {
                    brace_depth == c.body_depth
                        && matches!(c.kind, ContainerKind::Impl | ContainerKind::Trait)
                });
                defs.push(SymbolDefinition {
                    col_0: find_ident_col(raw_line, name),
                    name: name.to_string(),
                    kind: if in_type_body.is_some() {
                        SymbolDefKind::Method
                    } else {
                        SymbolDefKind::Function
                    },
                    container: in_type_body.map(|c| c.name.clone()),
                    line_0: line_idx,
                    signature: make_sig_preview(trimmed),
                });
            }
        } else if let Some((kind, name)) = parse_rust_type_decl(trimmed) {
            defs.push(SymbolDefinition {
                col_0: find_ident_col(raw_line, &name),
                name: name.clone(),
                kind,
                container: None,
                line_0: line_idx,
                signature: make_sig_preview(trimmed),
            });
            let ckind = match kind {
                SymbolDefKind::Struct => ContainerKind::Struct,
                SymbolDefKind::Enum => ContainerKind::Enum,
                SymbolDefKind::Trait => ContainerKind::Trait,
                _ => ContainerKind::Struct,
            };
            if !trimmed.ends_with(';') {
                pending_container = Some((ckind, name));
            }
        } else if let Some(target) = parse_rust_impl_target(trimmed) {
            pending_container = Some((ContainerKind::Impl, target));
        } else if let Some(after) = rest.strip_prefix("type ") {
            if let Some((name, _)) = split_first_ident(after.trim_start()) {
                let in_type_body = cur_container.as_ref().filter(|c| {
                    brace_depth == c.body_depth
                        && matches!(c.kind, ContainerKind::Impl | ContainerKind::Trait)
                });
                defs.push(SymbolDefinition {
                    col_0: find_ident_col(raw_line, name),
                    name: name.to_string(),
                    kind: SymbolDefKind::TypeAlias,
                    container: in_type_body.map(|c| c.name.clone()),
                    line_0: line_idx,
                    signature: make_sig_preview(trimmed),
                });
            }
        } else if let Some(after) = rest.strip_prefix("mod ") {
            if let Some((name, _)) = split_first_ident(after.trim_start()) {
                defs.push(SymbolDefinition {
                    col_0: find_ident_col(raw_line, name),
                    name: name.to_string(),
                    kind: SymbolDefKind::Module,
                    container: None,
                    line_0: line_idx,
                    signature: make_sig_preview(trimmed),
                });
            }
        } else if let Some(after) = rest.strip_prefix("macro_rules!") {
            if let Some((name, _)) = split_first_ident(after.trim_start()) {
                defs.push(SymbolDefinition {
                    col_0: find_ident_col(raw_line, name),
                    name: name.to_string(),
                    kind: SymbolDefKind::Macro,
                    container: None,
                    line_0: line_idx,
                    signature: make_sig_preview(trimmed),
                });
            }
        } else if let Some(after) = trimmed
            .strip_prefix("pub const ")
            .or_else(|| trimmed.strip_prefix("pub(crate) const "))
            .or_else(|| trimmed.strip_prefix("pub(super) const "))
            .or_else(|| trimmed.strip_prefix("const "))
            .or_else(|| trimmed.strip_prefix("pub static "))
            .or_else(|| trimmed.strip_prefix("pub(crate) static "))
            .or_else(|| trimmed.strip_prefix("static "))
        {
            let after = after.trim_start().strip_prefix("mut ").unwrap_or(after).trim_start();
            if !after.starts_with("fn ") {
                if let Some((name, sep)) = split_first_ident(after) {
                    if sep.trim_start().starts_with(':') {
                        let in_type_body = cur_container.as_ref().filter(|c| {
                            brace_depth == c.body_depth
                                && matches!(c.kind, ContainerKind::Impl | ContainerKind::Trait)
                        });
                        defs.push(SymbolDefinition {
                            col_0: find_ident_col(raw_line, name),
                            name: name.to_string(),
                            kind: SymbolDefKind::Constant,
                            container: in_type_body.map(|c| c.name.clone()),
                            line_0: line_idx,
                            signature: make_sig_preview(trimmed),
                        });
                    }
                }
            }
        } else if let Some(ref c) = cur_container {
            if brace_depth == c.body_depth {
                match c.kind {
                    ContainerKind::Struct => {
                        let field_rest = strip_rust_visibility(trimmed);
                        if let Some((fname, sep)) = split_first_ident(field_rest) {
                            if sep.trim_start().starts_with(':')
                                && !sep.trim_start().starts_with("::")
                                && !is_non_navigable_word(fname, LanguageId::Rust)
                            {
                                defs.push(SymbolDefinition {
                                    col_0: find_ident_col(raw_line, fname),
                                    name: fname.to_string(),
                                    kind: SymbolDefKind::Field,
                                    container: Some(c.name.clone()),
                                    line_0: line_idx,
                                    signature: format!(
                                        "{}.{}",
                                        c.name,
                                        make_sig_preview(trimmed.trim_end_matches(','))
                                    ),
                                });
                            }
                        }
                    }
                    ContainerKind::Enum => {
                        if let Some((vname, sep)) = split_first_ident(trimmed) {
                            let s = sep.trim_start();
                            if vname.chars().next().is_some_and(|ch| ch.is_ascii_uppercase())
                                && (s.is_empty()
                                    || s.starts_with(',')
                                    || s.starts_with('(')
                                    || s.starts_with('{')
                                    || s.starts_with('='))
                                && !is_non_navigable_word(vname, LanguageId::Rust)
                            {
                                defs.push(SymbolDefinition {
                                    col_0: find_ident_col(raw_line, vname),
                                    name: vname.to_string(),
                                    kind: SymbolDefKind::Variant,
                                    container: Some(c.name.clone()),
                                    line_0: line_idx,
                                    signature: format!(
                                        "{}::{}",
                                        c.name,
                                        make_sig_preview(trimmed.trim_end_matches(','))
                                    ),
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let prev_depth = brace_depth;
        brace_depth += opens - closes;
        if pending_container.is_some() && opens > 0 && brace_depth > prev_depth {
            if let Some((ck, cname)) = pending_container.take() {
                containers.push(ContainerFrame {
                    kind: ck,
                    name: cname,
                    body_depth: prev_depth + 1,
                });
            }
        } else if trimmed.ends_with(';') {
            pending_container = None;
        }
        while containers
            .last()
            .is_some_and(|c| brace_depth < c.body_depth)
        {
            containers.pop();
        }
    }
}

/// 在光标所在函数/方法作用域内查找局部变量或参数声明。
/// 返回 `(SymbolDefinition, fn_start_line, fn_end_line, cursor_is_on_decl)`。
pub fn find_enclosing_local_definition(
    source: &str,
    lang: LanguageId,
    line_0: usize,
    col_0: usize,
    symbol: &str,
) -> Option<(SymbolDefinition, usize, usize, bool)> {
    let lines: Vec<&str> = source.lines().collect();
    if line_0 >= lines.len() || symbol.is_empty() {
        return None;
    }
    let (fn_start, fn_end) = find_enclosing_function_bounds(&lines, lang, line_0)?;

    // 1. Scan local variable declarations inside [fn_start..=line_0] (nearest preceding wins!)
    let mut best_local: Option<SymbolDefinition> = None;
    for l_idx in fn_start..=line_0 {
        let raw = lines[l_idx];
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") || trimmed.starts_with('#') {
            continue;
        }
        if let Some((var_col, kind)) = match_local_binding_on_line(raw, lang, symbol) {
            // If cursor is on this exact line BEFORE the variable name in RHS, e.g. `let x = x + 1;`,
            // avoid matching self-shadowing RHS as own declaration!
            if l_idx == line_0 && col_0 > var_col + symbol.chars().count() {
                // Cursor is on the RHS of `let x = x;` -> keep previous `best_local` if any
                continue;
            }
            best_local = Some(SymbolDefinition {
                name: symbol.to_string(),
                kind,
                container: None,
                line_0: l_idx,
                col_0: var_col,
                signature: make_sig_preview(trimmed),
            });
        }
    }
    if let Some(def) = best_local {
        let on_decl = def.line_0 == line_0
            && col_0 >= def.col_0
            && col_0 <= def.col_0 + symbol.chars().count();
        return Some((def, fn_start, fn_end, on_decl));
    }

    // 2. Scan function signature parameters (supports multi-line headers)
    let header_end = (fn_start + 16).min(fn_end);
    for l_idx in fn_start..=header_end {
        let raw = lines[l_idx];
        if let Some(p_col) = match_param_on_header_line(raw, l_idx == fn_start, lang, symbol) {
            let def = SymbolDefinition {
                name: symbol.to_string(),
                kind: SymbolDefKind::Parameter,
                container: None,
                line_0: l_idx,
                col_0: p_col,
                signature: make_sig_preview(raw.trim()),
            };
            let on_decl = def.line_0 == line_0
                && col_0 >= def.col_0
                && col_0 <= def.col_0 + symbol.chars().count();
            return Some((def, fn_start, fn_end, on_decl));
        }
        if raw.contains('{') || (lang == LanguageId::Python && raw.trim_end().ends_with(':')) {
            break;
        }
    }

    None
}

fn is_function_header_line(trimmed: &str, lang: LanguageId) -> bool {
    match lang {
        LanguageId::Rust => strip_rust_visibility(trimmed).starts_with("fn "),
        LanguageId::Python => trimmed.starts_with("def ") || trimmed.starts_with("async def "),
        LanguageId::Go => trimmed.starts_with("func "),
        LanguageId::TypeScript
        | LanguageId::JavaScript
        | LanguageId::Vue
        | LanguageId::Svelte
        | LanguageId::Astro => {
            if trimmed.starts_with("function ")
                || trimmed.starts_with("async function ")
                || trimmed.starts_with("export function ")
                || trimmed.starts_with("export async function ")
                || trimmed.starts_with("export default function ")
                || ((trimmed.contains("=> {") || trimmed.ends_with("=>"))
                    && (trimmed.starts_with("const ")
                        || trimmed.starts_with("export const ")
                        || trimmed.starts_with("let ")))
            {
                return true;
            }
            // ES6 method shorthand (Vue Options API `methods: { handleClick(e) {`, class methods)
            let clean = trimmed
                .trim_start_matches("public ")
                .trim_start_matches("private ")
                .trim_start_matches("protected ")
                .trim_start_matches("static ")
                .trim_start_matches("async ")
                .trim_start();
            if trimmed.ends_with('{') {
                if let Some((name, rest)) = split_first_ident(clean) {
                    if rest.trim_start().starts_with('(')
                        && !is_non_navigable_word(name, LanguageId::TypeScript)
                    {
                        return true;
                    }
                }
            }
            false
        }
        LanguageId::Java | LanguageId::CSharp | LanguageId::Kotlin | LanguageId::Dart => {
            trimmed.contains('(') && !trimmed.starts_with("if") && !trimmed.starts_with("for") && !trimmed.starts_with("while") && !trimmed.starts_with("switch") && trimmed.ends_with('{')
        }
        _ => false,
    }
}

fn find_enclosing_function_bounds(
    lines: &[&str],
    lang: LanguageId,
    line_0: usize,
) -> Option<(usize, usize)> {
    if lang == LanguageId::Python {
        let cur_indent = lines[line_0].len() - lines[line_0].trim_start().len();
        let mut fn_start = None;
        let mut fn_indent = 0usize;
        for idx in (0..=line_0).rev() {
            let trimmed = lines[idx].trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = lines[idx].len() - lines[idx].trim_start().len();
            if is_function_header_line(trimmed, lang) && (idx == line_0 || indent < cur_indent) {
                fn_start = Some(idx);
                fn_indent = indent;
                break;
            }
        }
        let start = fn_start?;
        let mut end = start;
        for idx in (start + 1)..lines.len() {
            let trimmed = lines[idx].trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                end = idx;
                continue;
            }
            let indent = lines[idx].len() - lines[idx].trim_start().len();
            if indent <= fn_indent {
                break;
            }
            end = idx;
        }
        return Some((start, end));
    }

    // Brace-based languages: walk backwards tracking net braces to find enclosing function header
    let mut depth_from_line = 0i32;
    let mut fn_start = None;
    let lower_bound = line_0.saturating_sub(1200);
    for idx in (lower_bound..=line_0).rev() {
        let trimmed = lines[idx].trim();
        let (opens, closes) = count_code_braces(lines[idx], lang);
        if idx < line_0 {
            depth_from_line += closes - opens;
        }
        if is_function_header_line(trimmed, lang) && depth_from_line <= 0 {
            // Confirm this function actually opens a block containing line_0
            fn_start = Some(idx);
            break;
        }
    }
    let start = fn_start?;
    // Walk forward from `start` until matching closing brace
    let mut depth = 0i32;
    let mut seen_open = false;
    let mut end = lines.len().saturating_sub(1);
    for (idx, line) in lines.iter().enumerate().skip(start) {
        let (opens, closes) = count_code_braces(line, lang);
        if opens > 0 {
            seen_open = true;
        }
        depth += opens - closes;
        if seen_open && depth <= 0 {
            end = idx;
            break;
        }
    }
    if line_0 <= end {
        Some((start, end))
    } else {
        None
    }
}

fn match_local_binding_on_line(
    raw_line: &str,
    lang: LanguageId,
    symbol: &str,
) -> Option<(usize, SymbolDefKind)> {
    let trimmed = raw_line.trim_start();
    match lang {
        LanguageId::Rust => {
            // `let ... =` / `if let ... =` / `while let ... =` / `for ... in`
            if let Some(pat_part) = trimmed
                .strip_prefix("let ")
                .or_else(|| trimmed.strip_prefix("if let "))
                .or_else(|| trimmed.strip_prefix("else if let "))
                .or_else(|| trimmed.strip_prefix("while let "))
            {
                let lhs = pat_part.split('=').next().unwrap_or(pat_part);
                if pattern_binds_ident(lhs, symbol) {
                    let base_offset = raw_line.len() - pat_part.len();
                    let col = find_ident_col_after_byte(raw_line, base_offset, symbol);
                    return Some((col, SymbolDefKind::Variable));
                }
            } else if let Some(after_for) = trimmed.strip_prefix("for ") {
                if let Some((pat_part, _)) = after_for.split_once(" in ") {
                    if pattern_binds_ident(pat_part, symbol) {
                        let base_offset = raw_line.len() - after_for.len();
                        let col = find_ident_col_after_byte(raw_line, base_offset, symbol);
                        return Some((col, SymbolDefKind::Variable));
                    }
                }
            }
            None
        }
        LanguageId::TypeScript
        | LanguageId::JavaScript
        | LanguageId::Vue
        | LanguageId::Svelte
        | LanguageId::Astro => {
            if let Some(pat_part) = trimmed
                .strip_prefix("const ")
                .or_else(|| trimmed.strip_prefix("let "))
                .or_else(|| trimmed.strip_prefix("var "))
            {
                let lhs = pat_part.split('=').next().unwrap_or(pat_part);
                if pattern_binds_ident(lhs, symbol) {
                    let base_offset = raw_line.len() - pat_part.len();
                    return Some((
                        find_ident_col_after_byte(raw_line, base_offset, symbol),
                        SymbolDefKind::Variable,
                    ));
                }
            }
            None
        }
        LanguageId::Python => {
            if let Some(rest) = trimmed.strip_prefix("for ") {
                if let Some((lhs, _)) = rest.split_once(" in ") {
                    if pattern_binds_ident(lhs, symbol) {
                        let base_offset = raw_line.len() - rest.len();
                        return Some((
                            find_ident_col_after_byte(raw_line, base_offset, symbol),
                            SymbolDefKind::Variable,
                        ));
                    }
                }
            } else if let Some((lhs, rhs)) = trimmed.split_once('=') {
                if !rhs.starts_with('=') && !lhs.ends_with(['!', '<', '>', '+', '-', '*', '/']) {
                    let lhs_clean = lhs.split(':').next().unwrap_or(lhs);
                    if pattern_binds_ident(lhs_clean, symbol) {
                        return Some((find_ident_col(raw_line, symbol), SymbolDefKind::Variable));
                    }
                }
            }
            None
        }
        LanguageId::Go => {
            if let Some((lhs, _)) = trimmed.split_once(":=") {
                if pattern_binds_ident(lhs, symbol) {
                    return Some((find_ident_col(raw_line, symbol), SymbolDefKind::Variable));
                }
            } else if let Some(rest) = trimmed.strip_prefix("var ") {
                if let Some((ident, _)) = split_first_ident(rest.trim_start()) {
                    if ident == symbol {
                        return Some((find_ident_col(raw_line, symbol), SymbolDefKind::Variable));
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn pattern_binds_ident(pat: &str, symbol: &str) -> bool {
    // Strip Rust type annotation `: Type` at top level before scanning binding names
    let pat_no_type = strip_top_level_type_annotation(pat);
    for token in pat_no_type.split(|c: char| !is_ident_char(c)) {
        if token == symbol {
            return true;
        }
    }
    false
}

fn strip_top_level_type_annotation(pat: &str) -> &str {
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    let bytes = pat.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => paren += 1,
            b')' => paren -= 1,
            b'[' => bracket += 1,
            b']' => bracket -= 1,
            b'{' => brace += 1,
            b'}' => brace -= 1,
            b':' if paren == 0 && bracket == 0 && brace == 0 => {
                let next_colon = bytes.get(i + 1) == Some(&b':');
                let prev_colon = i > 0 && bytes[i - 1] == b':';
                if !next_colon && !prev_colon {
                    return &pat[..i];
                }
            }
            _ => {}
        }
    }
    pat
}

fn match_param_on_header_line(
    raw_line: &str,
    is_first_line: bool,
    lang: LanguageId,
    symbol: &str,
) -> Option<usize> {
    let slice = if is_first_line {
        let open_paren = raw_line.find('(')?;
        let rest = &raw_line[open_paren + 1..];
        rest.split(')').next().unwrap_or(rest)
    } else {
        raw_line.split(')').next().unwrap_or(raw_line)
    };
    let slice_offset = raw_line.len() - raw_line[raw_line.find(slice).unwrap_or(0)..].len();
    for seg in slice.split(',') {
        let clean = seg
            .trim()
            .trim_start_matches("mut ")
            .trim_start_matches("ref ")
            .trim_start_matches("readonly ")
            .trim_start_matches("final ")
            .trim();
        if clean.is_empty() || clean.starts_with('&') || clean == "self" || clean == "mut self" {
            continue;
        }
        let param_name = match lang {
            LanguageId::Java | LanguageId::CSharp | LanguageId::C | LanguageId::Cpp | LanguageId::Dart => {
                clean
                    .split('=')
                    .next()
                    .unwrap_or(clean)
                    .split_whitespace()
                    .last()
                    .unwrap_or("")
                    .trim_start_matches(['*', '&'])
            }
            LanguageId::Go => {
                clean.split_whitespace().next().unwrap_or("")
            }
            _ => {
                clean
                    .split([':', '='])
                    .next()
                    .unwrap_or(clean)
                    .trim()
                    .trim_start_matches("mut ")
                    .trim()
            }
        };
        if param_name == symbol {
            return Some(find_ident_col_after_byte(raw_line, slice_offset, symbol));
        }
    }
    None
}

fn find_ident_col_after_byte(raw_line: &str, start_byte: usize, ident: &str) -> usize {
    let prefix_chars = raw_line[..start_byte.min(raw_line.len())].chars().count();
    let tail = &raw_line[start_byte.min(raw_line.len())..];
    prefix_chars + find_ident_col(tail, ident)
}

/// 解析 ES / TypeScript / Vue / Svelte / Astro 文件中的所有 `import` 绑定（完整支持单行、多行、默认导入、命名导入、别名导入与命名空间导入）
pub fn extract_es_imports(source: &str, lang: LanguageId) -> Vec<EsImportBinding> {
    if !matches!(
        lang,
        LanguageId::TypeScript
            | LanguageId::JavaScript
            | LanguageId::Vue
            | LanguageId::Svelte
            | LanguageId::Astro
            | LanguageId::Html
    ) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let lines: Vec<&str> = source.lines().take(4000).collect();
    let mut i = 0usize;

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.starts_with("import ") || trimmed.starts_with("import{") {
            let start_line = i;
            let mut stmt = trimmed.to_string();
            let mut end_line = i;
            // Collect multi-line import until we see `from '...'` / `from "..."` or `;`
            while end_line + 1 < lines.len()
                && !stmt.contains(" from ")
                && !stmt.ends_with(';')
                && end_line - start_line < 32
            {
                let next_t = lines[end_line + 1].trim();
                if next_t.is_empty() {
                    end_line += 1;
                    continue;
                }
                stmt.push(' ');
                stmt.push_str(next_t);
                end_line += 1;
                if next_t.contains(" from ") || next_t.ends_with(';') {
                    break;
                }
            }

            if let Some(from_pos) = stmt.rfind(" from ") {
                let spec_raw = stmt[from_pos + 6..].trim().trim_end_matches(';').trim();
                let spec = spec_raw.trim_matches(['\'', '"', '`']).trim().to_string();
                if !spec.is_empty() {
                    let clause = stmt[..from_pos]
                        .trim()
                        .strip_prefix("import")
                        .unwrap_or("")
                        .trim();
                    let clause = clause.strip_prefix("type ").unwrap_or(clause).trim();

                    // Split into optional default/namespace part and optional `{ ... }` named block
                    let (before_brace, named_block) = if let Some(lb) = clause.find('{') {
                        let rb = clause.rfind('}').unwrap_or(clause.len());
                        (&clause[..lb], Some(&clause[lb + 1..rb]))
                    } else {
                        (clause, None)
                    };

                    // Default or `* as ns`
                    let default_part = before_brace.trim().trim_end_matches(',').trim();
                    if let Some(ns_rest) = default_part.strip_prefix("* as ") {
                        let ns = ns_rest.trim();
                        if !ns.is_empty() && ns.chars().all(is_ident_char) {
                            let (ln, col) =
                                locate_ident_in_lines(&lines, start_line, end_line, ns);
                            out.push(EsImportBinding {
                                local_name: ns.to_string(),
                                exported_name: None,
                                is_default: false,
                                is_namespace: true,
                                specifier: spec.clone(),
                                line_0: ln,
                                col_0: col,
                            });
                        }
                    } else if !default_part.is_empty()
                        && default_part.chars().next().is_some_and(is_ident_start)
                        && default_part.chars().all(is_ident_char)
                    {
                        let (ln, col) =
                            locate_ident_in_lines(&lines, start_line, end_line, default_part);
                        out.push(EsImportBinding {
                            local_name: default_part.to_string(),
                            exported_name: None,
                            is_default: true,
                            is_namespace: false,
                            specifier: spec.clone(),
                            line_0: ln,
                            col_0: col,
                        });
                    }

                    // Named imports `{ a, b as c, type D }`
                    if let Some(block) = named_block {
                        for item in block.split(',') {
                            let clean = item
                                .trim()
                                .strip_prefix("type ")
                                .unwrap_or(item.trim())
                                .trim();
                            if clean.is_empty() {
                                continue;
                            }
                            let (exp, loc) = if let Some((e, l)) = clean.split_once(" as ") {
                                (e.trim(), l.trim())
                            } else {
                                (clean, clean)
                            };
                            if !loc.is_empty()
                                && loc.chars().next().is_some_and(is_ident_start)
                                && loc.chars().all(is_ident_char)
                            {
                                let (ln, col) =
                                    locate_ident_in_lines(&lines, start_line, end_line, loc);
                                out.push(EsImportBinding {
                                    local_name: loc.to_string(),
                                    exported_name: Some(exp.to_string()),
                                    is_default: false,
                                    is_namespace: false,
                                    specifier: spec.clone(),
                                    line_0: ln,
                                    col_0: col,
                                });
                            }
                        }
                    }
                }
            }
            i = end_line + 1;
            continue;
        }
        i += 1;
    }

    out
}

fn locate_ident_in_lines(
    lines: &[&str],
    start_line: usize,
    end_line: usize,
    ident: &str,
) -> (usize, usize) {
    for l in start_line..=end_line.min(lines.len().saturating_sub(1)) {
        if lines[l].contains(ident) {
            return (l, find_ident_col(lines[l], ident));
        }
    }
    (start_line, 0)
}

/// 提取当前文件中导入目标符号的模块/路径关键词，用于在多个同名定义间优先定位已导入的文件。
pub fn extract_import_hints(source: &str, lang: LanguageId, symbol: &str) -> Vec<String> {
    let mut hints = Vec::new();
    if symbol.is_empty() {
        return hints;
    }
    if matches!(
        lang,
        LanguageId::TypeScript
            | LanguageId::JavaScript
            | LanguageId::Vue
            | LanguageId::Svelte
            | LanguageId::Astro
            | LanguageId::Html
    ) {
        for imp in extract_es_imports(source, lang) {
            if imp.local_name == symbol || imp.exported_name.as_deref() == Some(symbol) {
                for seg in imp.specifier.split(['/', '\\', '.']) {
                    if !seg.is_empty() && !matches!(seg, "index" | "@" | "~" | "#") {
                        hints.push(seg.to_ascii_lowercase());
                    }
                }
            }
        }
        hints.sort();
        hints.dedup();
        return hints;
    }
    for raw in source.lines().take(260) {
        let trimmed = raw.trim();
        if !trimmed.contains(symbol) {
            continue;
        }
        match lang {
            LanguageId::Rust => {
                if trimmed.starts_with("use ") || trimmed.starts_with("pub use ") {
                    for seg in trimmed
                        .trim_start_matches("pub ")
                        .trim_start_matches("use ")
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                    {
                        if !seg.is_empty()
                            && seg != symbol
                            && !matches!(seg, "crate" | "super" | "self" | "as" | "std")
                        {
                            hints.push(seg.to_ascii_lowercase());
                        }
                    }
                }
            }
            LanguageId::Python => {
                if let Some(rest) = trimmed.strip_prefix("from ") {
                    if let Some((mod_path, _)) = rest.split_once(" import ") {
                        for seg in mod_path.trim().split('.') {
                            if !seg.is_empty() {
                                hints.push(seg.to_ascii_lowercase());
                            }
                        }
                    }
                }
            }
            LanguageId::Java | LanguageId::Kotlin => {
                if let Some(rest) = trimmed.strip_prefix("import ") {
                    for seg in rest.trim_end_matches(';').split('.') {
                        if !seg.is_empty() && seg != symbol {
                            hints.push(seg.to_ascii_lowercase());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    hints.sort();
    hints.dedup();
    hints
}

/// 基于语法词法分析的全词符号引用查找（严格跳过注释、字符串、数字与子串误匹配；
/// 对 Vue / Svelte / Astro 完整支持 `<template>` 表达式、指令、组件标签含 kebab-case 互通，并返回每行精确语法高亮 spans）。
pub fn find_symbol_references_in_source(
    source: &str,
    lang: LanguageId,
    symbol: &str,
    line_range: Option<(usize, usize)>,
    exclude_pos: Option<(usize, usize)>,
    max_hits: usize,
) -> Vec<SymbolReferenceHit> {
    let mut hits = Vec::new();
    let target = symbol.trim();
    if target.is_empty() || max_hits == 0 {
        return hits;
    }
    let target_chars: Vec<char> = target.chars().collect();
    let tlen = target_chars.len();
    let kebab_target = if lang.is_sfc_or_html() {
        pascal_to_kebab(target)
    } else {
        None
    };
    let mut state = HighlightState::default();

    for (line_idx, raw_line) in source.lines().enumerate() {
        if let Some((min_l, max_l)) = line_range {
            if line_idx > max_l {
                break;
            }
            if line_idx < min_l {
                advance_highlight_state(raw_line, lang, &mut state);
                continue;
            }
        }
        if raw_line.len() > 8192 {
            continue;
        }
        let state_before = state;
        let line_may_match = raw_line.contains(target)
            || kebab_target
                .as_deref()
                .is_some_and(|k| raw_line.contains(k));
        if !line_may_match {
            advance_highlight_state(raw_line, lang, &mut state);
            continue;
        }
        let spans = highlight_line_with_state(raw_line, lang, &mut state);

        // Skip `<style>` CSS rules when searching code/component symbols inside SFC files
        if lang.is_sfc_or_html() && state_before.section == MarkupSection::Style {
            continue;
        }

        let in_markup_line =
            lang.is_sfc_or_html() && state_before.section == MarkupSection::Markup;
        let mut in_mustache = state_before.in_mustache;
        let mut brace_expr_depth = state_before.brace_expr_depth as usize;
        let mut in_directive_quote = matches!(
            state_before.markup_attr_quote,
            crate::MarkupAttrQuote::DirectiveDouble | crate::MarkupAttrQuote::DirectiveSingle
        );
        let mut last_was_directive_attr = state_before.markup_last_attr_was_directive;
        let mut prev_was_closing_tag_open = false;

        let mut cached_line_preview: Option<(String, Vec<HighlightSpan>)> = None;

        let mut cur_col = 0usize;
        for sp in &spans {
            let span_len = sp.text.chars().count();

            if in_markup_line {
                // Track markup context transitions so plain HTML text is never falsely matched
                if sp.kind == TokenKind::Keyword && sp.text == "</" {
                    prev_was_closing_tag_open = true;
                    cur_col += span_len;
                    continue;
                }
                if sp.kind == TokenKind::MacroOrDecorator {
                    if sp.text == "{{" {
                        in_mustache = true;
                        prev_was_closing_tag_open = false;
                        cur_col += span_len;
                        continue;
                    }
                    if sp.text == "}}" {
                        in_mustache = false;
                        prev_was_closing_tag_open = false;
                        cur_col += span_len;
                        continue;
                    }
                    if sp.text == "{" {
                        brace_expr_depth += 1;
                        prev_was_closing_tag_open = false;
                        cur_col += span_len;
                        continue;
                    }
                    if sp.text == "}" {
                        brace_expr_depth = brace_expr_depth.saturating_sub(1);
                        prev_was_closing_tag_open = false;
                        cur_col += span_len;
                        continue;
                    }
                    // Directive attribute such as `@select`, `:title`, `:user-id`, `v-if`
                    last_was_directive_attr = true;
                    if let Some(stripped) = sp
                        .text
                        .strip_prefix(':')
                        .or_else(|| sp.text.strip_prefix('@'))
                        .or_else(|| sp.text.strip_prefix('#'))
                    {
                        let base = stripped.split('.').next().unwrap_or(stripped);
                        let matched_attr = base == target
                            || kebab_target.as_deref() == Some(base)
                            || (base.contains('-') && kebab_to_camel(base) == target);
                        if matched_attr && !is_builtin_template_directive_word(base) {
                            let hit_col = cur_col + 1;
                            let base_len = base.chars().count();
                            let is_excluded = exclude_pos.is_some_and(|(el, ec)| {
                                el == line_idx && ec.abs_diff(hit_col) <= base_len
                            });
                            if !is_excluded {
                                let (preview, lspans) = cached_line_preview.get_or_insert_with(|| {
                                    (raw_line.trim().to_string(), trim_highlight_spans(spans.clone()))
                                });
                                hits.push(SymbolReferenceHit {
                                    line_0: line_idx,
                                    col_0: hit_col,
                                    end_col_0: hit_col + base_len,
                                    line_preview: preview.clone(),
                                    line_spans: lspans.clone(),
                                    match_text: base.to_string(),
                                });
                                if hits.len() >= max_hits {
                                    return hits;
                                }
                            }
                        }
                    }
                    prev_was_closing_tag_open = false;
                    cur_col += span_len;
                    continue;
                }
                if sp.kind == TokenKind::String && (sp.text == "\"" || sp.text == "'") {
                    if in_directive_quote {
                        in_directive_quote = false;
                        last_was_directive_attr = false;
                    } else if last_was_directive_attr {
                        in_directive_quote = true;
                    }
                    prev_was_closing_tag_open = false;
                    cur_col += span_len;
                    continue;
                }
                // Component tag in template: `<UserCard>` or `<user-card>` (skip closing `</UserCard>`)
                if sp.kind == TokenKind::Type && !in_mustache && brace_expr_depth == 0 && !in_directive_quote {
                    let is_comp_match = !prev_was_closing_tag_open
                        && (sp.text == target || kebab_target.as_deref() == Some(sp.text.as_str()));
                    if is_comp_match {
                        let hit_col = cur_col;
                        let is_excluded = exclude_pos.is_some_and(|(el, ec)| {
                            el == line_idx && ec.abs_diff(hit_col) <= span_len
                        });
                        if !is_excluded {
                            let (preview, lspans) = cached_line_preview.get_or_insert_with(|| {
                                (raw_line.trim().to_string(), trim_highlight_spans(spans.clone()))
                            });
                            hits.push(SymbolReferenceHit {
                                line_0: line_idx,
                                col_0: hit_col,
                                end_col_0: hit_col + span_len,
                                line_preview: preview.clone(),
                                line_spans: lspans.clone(),
                                match_text: sp.text.clone(),
                            });
                            if hits.len() >= max_hits {
                                return hits;
                            }
                        }
                    }
                    prev_was_closing_tag_open = false;
                    cur_col += span_len;
                    continue;
                }
                if sp.kind == TokenKind::Keyword && (sp.text == ">" || sp.text == "/>") {
                    last_was_directive_attr = false;
                    in_directive_quote = false;
                }
                prev_was_closing_tag_open = false;

                // Only inspect identifier matches inside template code expressions (`{{ ... }}`, `{ ... }`, directive `"..."`)
                if !in_mustache && brace_expr_depth == 0 && !in_directive_quote {
                    cur_col += span_len;
                    continue;
                }
            }

            if !matches!(
                sp.kind,
                TokenKind::Comment | TokenKind::String | TokenKind::Number | TokenKind::Keyword
            ) && span_len >= tlen
                && sp.text.contains(target)
            {
                let span_chars: Vec<char> = sp.text.chars().collect();
                let mut i = 0usize;
                while i + tlen <= span_len {
                    if span_chars[i..i + tlen] == target_chars[..] {
                        let left_ok = i == 0 || !is_ident_char(span_chars[i - 1]);
                        let right_ok =
                            i + tlen == span_len || !is_ident_char(span_chars[i + tlen]);
                        if left_ok && right_ok {
                            let hit_col = cur_col + i;
                            let is_excluded = exclude_pos.is_some_and(|(el, ec)| {
                                el == line_idx && ec.abs_diff(hit_col) <= tlen
                            });
                            if !is_excluded {
                                let (preview, lspans) = cached_line_preview.get_or_insert_with(|| {
                                    (raw_line.trim().to_string(), trim_highlight_spans(spans.clone()))
                                });
                                hits.push(SymbolReferenceHit {
                                    line_0: line_idx,
                                    col_0: hit_col,
                                    end_col_0: hit_col + tlen,
                                    line_preview: preview.clone(),
                                    line_spans: lspans.clone(),
                                    match_text: target.to_string(),
                                });
                                if hits.len() >= max_hits {
                                    return hits;
                                }
                            }
                            i += tlen;
                            continue;
                        }
                    }
                    i += 1;
                }
            }
            cur_col += span_len;
        }
    }
    hits
}

/// 依据调用/成员/路径/导入上下文为候选符号定义打分，用于精准跳转与多候选排序。
pub fn score_definition_for_context(
    def: &SymbolDefinition,
    ctx: &SymbolUsageContext,
    import_hints: &[String],
    file_rel_path: &str,
    same_file: bool,
    same_lang: bool,
) -> i32 {
    let mut score = 100;
    if same_lang {
        score += 40;
    }
    if same_file {
        score += 25;
    }

    // Qualifier / container match (`HitAction::ToggleSmartDispatch`, `self.agent_hub`)
    if let Some(ref q) = ctx.qualifier {
        if let Some(ref c) = def.container {
            if c == q {
                score += 180;
            } else if c.eq_ignore_ascii_case(q) {
                score += 80;
            } else {
                score -= 40;
            }
        } else if def.kind == SymbolDefKind::Module {
            score += 20;
        } else if matches!(ctx.access_kind, SymbolAccessKind::MemberDot) {
            score -= 60;
        }
    }

    // Access kind affinity
    match ctx.access_kind {
        SymbolAccessKind::MemberDot => {
            if def.kind.is_member() {
                score += 65;
            } else {
                score -= 50;
            }
            if ctx.is_call && def.kind == SymbolDefKind::Method {
                score += 40;
            } else if !ctx.is_call && def.kind == SymbolDefKind::Field {
                score += 40;
            }
        }
        SymbolAccessKind::PathScope => {
            if matches!(
                def.kind,
                SymbolDefKind::Variant
                    | SymbolDefKind::Method
                    | SymbolDefKind::Function
                    | SymbolDefKind::Constant
                    | SymbolDefKind::Struct
                    | SymbolDefKind::Enum
                    | SymbolDefKind::Trait
                    | SymbolDefKind::TypeAlias
            ) {
                score += 45;
            }
        }
        SymbolAccessKind::TypeContext => {
            if def.kind.is_type_like() {
                score += 90;
            } else {
                score -= 40;
            }
        }
        SymbolAccessKind::Bare => {
            if ctx.is_macro && def.kind == SymbolDefKind::Macro {
                score += 120;
            } else if ctx.is_call && def.kind.is_callable() {
                score += 60;
            } else if !ctx.is_call && def.kind.is_type_like() {
                score += 35;
            }
            // Bare usage usually prefers top-level items over unrelated struct fields
            if def.kind == SymbolDefKind::Field {
                score -= 50;
            }
        }
    }

    // Import path hint match
    if !import_hints.is_empty() {
        let rel_lower = file_rel_path.to_ascii_lowercase().replace('\\', "/");
        for hint in import_hints {
            if rel_lower.contains(hint) {
                score += 60;
                break;
            }
        }
    }

    score
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_navigable_symbol_skips_keywords_comments_strings_and_numbers() {
        let line = "pub fn compute(count: usize) -> i32 { // comment_word\n";
        let st = HighlightState::default();
        // `pub` and `fn` are keywords -> None
        assert!(navigable_symbol_at_line_col(line, 1, LanguageId::Rust, st).is_none());
        assert!(navigable_symbol_at_line_col(line, 4, LanguageId::Rust, st).is_none());
        // `compute` is a function -> Some
        let (sym, sc, ec, _) =
            navigable_symbol_at_line_col(line, 9, LanguageId::Rust, st).unwrap();
        assert_eq!(sym, "compute");
        assert_eq!(&line[sc..ec], "compute");
        // `comment_word` inside comment -> None
        let comment_col = line.find("comment_word").unwrap();
        assert!(navigable_symbol_at_line_col(line, comment_col + 2, LanguageId::Rust, st).is_none());

        let str_line = "let msg = \"hello_world\"; let n = 12345;";
        let str_col = str_line.find("hello_world").unwrap();
        assert!(navigable_symbol_at_line_col(str_line, str_col + 2, LanguageId::Rust, st).is_none());
        let num_col = str_line.find("12345").unwrap();
        assert!(navigable_symbol_at_line_col(str_line, num_col + 1, LanguageId::Rust, st).is_none());
    }

    #[test]
    fn test_extract_rust_fields_variants_methods_and_context() {
        let src = r#"
pub enum Action {
    OpenFile,
    CloseTab(usize),
}

pub struct App {
    pub active_tab: usize,
    title: String,
}

impl App {
    pub fn reset_tab(&mut self, next_idx: usize) {
        let local_val = next_idx + 1;
        self.active_tab = local_val;
        let _ = Action::CloseTab(self.active_tab);
    }
}
"#;
        let defs = extract_file_definitions(src, LanguageId::Rust);
        assert!(defs
            .iter()
            .any(|d| d.name == "OpenFile" && d.kind == SymbolDefKind::Variant && d.container.as_deref() == Some("Action")));
        assert!(defs
            .iter()
            .any(|d| d.name == "CloseTab" && d.kind == SymbolDefKind::Variant && d.container.as_deref() == Some("Action")));
        assert!(defs
            .iter()
            .any(|d| d.name == "active_tab" && d.kind == SymbolDefKind::Field && d.container.as_deref() == Some("App")));
        assert!(defs
            .iter()
            .any(|d| d.name == "reset_tab" && d.kind == SymbolDefKind::Method && d.container.as_deref() == Some("App")));

        // Context on `self.active_tab` resolves qualifier to `App`!
        let active_line = src
            .lines()
            .position(|l| l.contains("self.active_tab = local_val;"))
            .unwrap();
        let active_col = src.lines().nth(active_line).unwrap().find("active_tab").unwrap();
        let ctx = analyze_symbol_usage_context(src, LanguageId::Rust, active_line, active_col).unwrap();
        assert_eq!(ctx.symbol, "active_tab");
        assert_eq!(ctx.access_kind, SymbolAccessKind::MemberDot);
        assert_eq!(ctx.qualifier.as_deref(), Some("App"));

        // Context on `Action::CloseTab` resolves qualifier to `Action`!
        let variant_line = src
            .lines()
            .position(|l| l.contains("Action::CloseTab"))
            .unwrap();
        let variant_col = src.lines().nth(variant_line).unwrap().find("CloseTab").unwrap();
        let vctx = analyze_symbol_usage_context(src, LanguageId::Rust, variant_line, variant_col).unwrap();
        assert_eq!(vctx.qualifier.as_deref(), Some("Action"));
        assert_eq!(vctx.access_kind, SymbolAccessKind::PathScope);

        // Local variable `local_val` & parameter `next_idx` resolution
        let local_col = src.lines().nth(active_line).unwrap().find("local_val").unwrap();
        let (loc_def, fn_s, fn_e, on_decl) =
            find_enclosing_local_definition(src, LanguageId::Rust, active_line, local_col, "local_val")
                .unwrap();
        assert!(!on_decl);
        assert_eq!(loc_def.kind, SymbolDefKind::Variable);
        assert!(fn_s < active_line && active_line < fn_e);

        let param_use_line = src
            .lines()
            .position(|l| l.contains("let local_val = next_idx + 1;"))
            .unwrap();
        let param_col = src.lines().nth(param_use_line).unwrap().find("next_idx").unwrap();
        let (pdef, _, _, p_on_decl) =
            find_enclosing_local_definition(src, LanguageId::Rust, param_use_line, param_col, "next_idx")
                .unwrap();
        assert!(!p_on_decl);
        assert_eq!(pdef.kind, SymbolDefKind::Parameter);
    }

    #[test]
    fn test_lexed_references_exclude_comments_strings_and_substrings() {
        let src = r#"
fn render() {
    // render in comment should be ignored
    let s = "render in string should be ignored";
    let renderer = 1;
    render();
    let x = render;
}
"#;
        let hits = find_symbol_references_in_source(src, LanguageId::Rust, "render", None, Some((1, 3)), 50);
        assert_eq!(hits.len(), 2);
        assert!(hits[0].line_preview.contains("render();"));
        assert!(hits[1].line_preview.contains("let x = render;"));
        assert!(!hits[0].line_spans.is_empty());
    }

    #[test]
    fn test_vue_script_setup_options_api_and_template_references() {
        let vue_setup = r#"<template>
  <div class="card">
    <p>Plain count prose should be ignored</p>
    <UserCard :title="pageTitle" @select="handleSelect" />
    <user-card v-if="isVisible" :user-id="userId" />
    <button @click="increment">{{ count }}</button>
  </div>
</template>

<script setup lang="ts">
import {
  ref,
  computed,
} from 'vue'
import UserCard from './UserCard.vue'
import { formatTitle } from '@/utils/format'

defineOptions({ name: 'CounterPage' })
const props = defineProps<{
  pageTitle: string
  userId?: number
}>()
const count = ref(0)
const isVisible = ref(true)
const { activeName, totalItems } = useStore()
function increment() {
  count.value++
}
const handleSelect = (id: number) => {
  count.value = id
}
</script>

<style scoped>
.count {
  color: red;
}
</style>
"#;
        let defs = extract_file_definitions_with_path(
            vue_setup,
            LanguageId::Vue,
            Some(Path::new("src/pages/CounterPage.vue")),
        );
        assert!(defs.iter().any(|d| d.name == "CounterPage" && d.kind == SymbolDefKind::Class));
        assert!(defs.iter().any(|d| d.name == "pageTitle" && d.kind == SymbolDefKind::Field));
        assert!(defs.iter().any(|d| d.name == "userId" && d.kind == SymbolDefKind::Field));
        assert!(defs.iter().any(|d| d.name == "count"));
        assert!(defs.iter().any(|d| d.name == "activeName" && d.kind == SymbolDefKind::Variable));
        assert!(defs.iter().any(|d| d.name == "totalItems" && d.kind == SymbolDefKind::Variable));
        assert!(defs.iter().any(|d| d.name == "increment" && d.kind == SymbolDefKind::Function));
        assert!(defs.iter().any(|d| d.name == "handleSelect" && d.kind == SymbolDefKind::Function));

        // Multi-line ES import parser extracts all imports even below `<template>`
        let imps = extract_es_imports(vue_setup, LanguageId::Vue);
        assert!(imps
            .iter()
            .any(|i| i.local_name == "UserCard" && i.is_default && i.specifier == "./UserCard.vue"));
        assert!(imps.iter().any(|i| i.local_name == "formatTitle"
            && i.exported_name.as_deref() == Some("formatTitle")
            && i.specifier == "@/utils/format"));

        // References for `count`: matches `{{ count }}` and `count.value++` & `count.value = id`,
        // MUST skip `<p>Plain count prose...</p>` AND `.count {` in `<style>`!
        let count_decl_line = vue_setup
            .lines()
            .position(|l| l.contains("const count = ref(0)"))
            .unwrap();
        let count_decl_col = vue_setup
            .lines()
            .nth(count_decl_line)
            .unwrap()
            .find("count")
            .unwrap();
        let count_refs = find_symbol_references_in_source(
            vue_setup,
            LanguageId::Vue,
            "count",
            None,
            Some((count_decl_line, count_decl_col)),
            50,
        );
        assert_eq!(count_refs.len(), 3);
        assert!(count_refs[0].line_preview.contains("{{ count }}"));
        assert!(count_refs[0]
            .line_spans
            .iter()
            .any(|s| s.kind == TokenKind::MacroOrDecorator && s.text == "{{"));
        assert!(count_refs[1].line_preview.contains("count.value++"));
        assert!(count_refs[1]
            .line_spans
            .iter()
            .any(|s| s.kind == TokenKind::FieldOrProperty && s.text == "value"));
        assert!(!count_refs.iter().any(|r| r.line_preview.contains("Plain count prose")));
        assert!(!count_refs.iter().any(|r| r.line_preview.contains(".count")));

        // Component references for `UserCard`: matches `<UserCard ...>`, `<user-card ...>` AND `import UserCard`!
        let uc_refs = find_symbol_references_in_source(vue_setup, LanguageId::Vue, "UserCard", None, None, 50);
        assert_eq!(uc_refs.len(), 3);
        assert!(uc_refs.iter().any(|r| r.match_text == "UserCard" && r.line_preview.contains("<UserCard")));
        assert!(uc_refs.iter().any(|r| r.match_text == "user-card" && r.line_preview.contains("<user-card")));
        assert!(uc_refs.iter().any(|r| r.line_preview.contains("import UserCard")));

        // Kebab-case tag `<user-card>` resolves to canonical PascalCase `UserCard`
        let kebab_line = vue_setup.lines().find(|l| l.contains("<user-card")).unwrap();
        let kebab_col = kebab_line.find("user-card").unwrap() + 2;
        let (sym, sc, ec, _) =
            navigable_symbol_at_line_col(kebab_line, kebab_col, LanguageId::Vue, HighlightState::default())
                .unwrap();
        assert_eq!(sym, "UserCard");
        assert_eq!(&kebab_line[sc..ec], "user-card");

        // Vue Options API (`data`, `computed`, `methods`, `props`, `name`)
        let vue_options = r#"<template>
  <button @click="saveItem">{{ message }}</button>
</template>
<script>
export default {
  name: 'LegacyPanel',
  props: {
    initialText: String,
  },
  data() {
    return {
      message: 'hello',
    }
  },
  computed: {
    upperMessage() {
      return this.message.toUpperCase()
    },
  },
  methods: {
    saveItem(evt) {
      const payload = evt
      console.log(this.message, payload)
    },
  },
}
</script>
"#;
        let opt_defs = extract_file_definitions(vue_options, LanguageId::Vue);
        assert!(opt_defs.iter().any(|d| d.name == "LegacyPanel" && d.kind == SymbolDefKind::Class));
        assert!(opt_defs.iter().any(|d| d.name == "initialText" && d.kind == SymbolDefKind::Field));
        assert!(opt_defs.iter().any(|d| d.name == "message" && d.kind == SymbolDefKind::Field));
        assert!(opt_defs.iter().any(|d| d.name == "upperMessage" && d.kind == SymbolDefKind::Method));
        assert!(opt_defs.iter().any(|d| d.name == "saveItem" && d.kind == SymbolDefKind::Method));

        // Local variable inside Options API method shorthand resolves cleanly
        let log_line = vue_options.lines().position(|l| l.contains("console.log")).unwrap();
        let payload_col = vue_options.lines().nth(log_line).unwrap().find("payload").unwrap();
        let (pdef, _, _, on_decl) =
            find_enclosing_local_definition(vue_options, LanguageId::Vue, log_line, payload_col, "payload")
                .unwrap();
        assert!(!on_decl);
        assert_eq!(pdef.kind, SymbolDefKind::Variable);
    }
}

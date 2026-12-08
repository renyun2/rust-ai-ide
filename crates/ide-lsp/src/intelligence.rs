use anyhow::{anyhow, Result};
use ide_core::LanguageId;
use lsp_types::Uri;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;

use crate::{file_url_to_path, find_executable_in_path, IdeDiagnostic};

#[cfg(target_os = "windows")]
use crate::CREATE_NO_WINDOW;

// ============================================================================
// Core LSP Intelligence Data Structures
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspCompletionKind {
    Keyword,
    Function,
    Method,
    Field,
    Variable,
    Struct,
    Class,
    Enum,
    Module,
    Snippet,
    Property,
    Constant,
}

impl LspCompletionKind {
    pub fn badge(&self) -> &'static str {
        match self {
            Self::Keyword => "kw",
            Self::Function => "fn",
            Self::Method => "m",
            Self::Field => "f",
            Self::Variable => "v",
            Self::Struct => "S",
            Self::Class => "C",
            Self::Enum => "E",
            Self::Module => "M",
            Self::Snippet => "sn",
            Self::Property => "p",
            Self::Constant => "c",
        }
    }

    pub fn from_lsp_kind(kind: Option<u64>) -> Self {
        match kind {
            Some(2) => Self::Method,
            Some(3) | Some(4) => Self::Function,
            Some(5) | Some(23) => Self::Field,
            Some(6) | Some(18) => Self::Variable,
            Some(7) | Some(8) => Self::Class,
            Some(9) | Some(17) | Some(19) => Self::Module,
            Some(10) => Self::Property,
            Some(11) | Some(12) | Some(16) | Some(20) | Some(21) => Self::Constant,
            Some(13) => Self::Enum,
            Some(14) | Some(24) => Self::Keyword,
            Some(15) => Self::Snippet,
            Some(22) | Some(25) => Self::Struct,
            _ => Self::Variable,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspCompletionItem {
    pub label: String,
    pub kind: LspCompletionKind,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    pub insert_text: String,
    pub sort_score: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspParameterInfo {
    pub label: String,
    pub documentation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspSignatureInfo {
    pub label: String,
    pub documentation: Option<String>,
    pub parameters: Vec<LspParameterInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspSignatureHelp {
    pub signatures: Vec<LspSignatureInfo>,
    pub active_signature: usize,
    pub active_parameter: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspTextEdit {
    pub start_line_0: usize,
    pub start_col_0: usize,
    pub end_line_0: usize,
    pub end_col_0: usize,
    pub new_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspWorkspaceEdit {
    pub changes: Vec<(PathBuf, Vec<LspTextEdit>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspCodeAction {
    pub title: String,
    pub kind: String,
    pub is_preferred: bool,
    pub edit: Option<LspWorkspaceEdit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LspInlayHintKind {
    Type,
    Parameter,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspInlayHint {
    pub line_0: usize,
    pub col_0: usize,
    pub label: String,
    pub kind: LspInlayHintKind,
}

// ============================================================================
// LSP JSON Response Parsers
// ============================================================================

fn extract_markup_or_string(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
        return None;
    }
    if let Some(obj) = val.as_object() {
        if let Some(s) = obj.get("value").and_then(|v| v.as_str()) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

/// Strips LSP snippet syntax (`${1:foo}` -> `foo`, `${1|a,b|}` -> `a`, `$0`/`$1` -> ``).
fn strip_lsp_snippet_syntax(raw: &str) -> String {
    if !raw.contains('$') {
        return raw.to_string();
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && matches!(chars[i + 1], '$' | '}' | '\\') {
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if chars[i] == '$' {
            if i + 1 < chars.len() && chars[i + 1] == '{' {
                // Find matching '}'
                let mut depth = 1usize;
                let mut j = i + 2;
                while j < chars.len() && depth > 0 {
                    if chars[j] == '\\' && j + 1 < chars.len() {
                        j += 2;
                        continue;
                    }
                    if chars[j] == '{' {
                        depth += 1;
                    } else if chars[j] == '}' {
                        depth -= 1;
                    }
                    if depth > 0 {
                        j += 1;
                    }
                }
                if depth == 0 {
                    let inner: String = chars[i + 2..j].iter().collect();
                    if let Some((_, default_val)) = inner.split_once(':') {
                        out.push_str(&strip_lsp_snippet_syntax(default_val));
                    } else if let Some((_, choices)) = inner.split_once('|') {
                        let clean = choices.trim_end_matches('|');
                        if let Some(first) = clean.split(',').next() {
                            out.push_str(first);
                        }
                    }
                    i = j + 1;
                    continue;
                }
            } else if i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
                i += 2;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn parse_completion_result(result: &Value) -> Vec<LspCompletionItem> {
    let items_arr = if let Some(arr) = result.as_array() {
        arr
    } else if let Some(arr) = result.get("items").and_then(|v| v.as_array()) {
        arr
    } else {
        return Vec::new();
    };

    let mut entries: Vec<(bool, String, LspCompletionItem)> = Vec::with_capacity(items_arr.len());
    for item in items_arr {
        let Some(label) = item.get("label").and_then(|v| v.as_str()) else {
            continue;
        };
        if label.is_empty() {
            continue;
        }
        let kind = LspCompletionKind::from_lsp_kind(item.get("kind").and_then(|v| v.as_u64()));
        let detail = item
            .get("detail")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let documentation = item.get("documentation").and_then(extract_markup_or_string);
        let raw_insert = item
            .get("textEdit")
            .and_then(|te| te.get("newText"))
            .and_then(|v| v.as_str())
            .or_else(|| item.get("insertText").and_then(|v| v.as_str()))
            .unwrap_or(label);
        let insert_text = strip_lsp_snippet_syntax(raw_insert);
        let preselect = item
            .get("preselect")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let sort_text = item
            .get("sortText")
            .and_then(|v| v.as_str())
            .unwrap_or(label)
            .to_string();

        entries.push((
            preselect,
            sort_text,
            LspCompletionItem {
                label: label.to_string(),
                kind,
                detail,
                documentation,
                insert_text,
                sort_score: 0,
            },
        ));
    }

    entries.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.label.cmp(&b.2.label))
    });

    let total = entries.len() as i32;
    entries
        .into_iter()
        .enumerate()
        .map(|(idx, (preselect, _, mut item))| {
            item.sort_score = (if preselect { 1000 } else { 0 }) + (total - idx as i32).max(1);
            item
        })
        .collect()
}

fn slice_utf16_range(text: &str, start_u16: usize, end_u16: usize) -> Option<String> {
    if start_u16 > end_u16 {
        return None;
    }
    let mut u16_pos = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let next_u16 = u16_pos + ch.len_utf16();
        if u16_pos >= start_u16 && next_u16 <= end_u16 {
            out.push(ch);
        }
        u16_pos = next_u16;
        if u16_pos >= end_u16 {
            break;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

pub fn parse_signature_help_result(result: &Value) -> Option<LspSignatureHelp> {
    let sig_arr = result.get("signatures")?.as_array()?;
    if sig_arr.is_empty() {
        return None;
    }

    let mut signatures = Vec::with_capacity(sig_arr.len());
    for sig_val in sig_arr {
        let Some(label) = sig_val.get("label").and_then(|v| v.as_str()) else {
            continue;
        };
        let documentation = sig_val.get("documentation").and_then(extract_markup_or_string);
        let mut parameters = Vec::new();
        if let Some(params_arr) = sig_val.get("parameters").and_then(|v| v.as_array()) {
            for p_val in params_arr {
                let p_label = if let Some(s) = p_val.get("label").and_then(|v| v.as_str()) {
                    Some(s.to_string())
                } else if let Some(pair) = p_val.get("label").and_then(|v| v.as_array()) {
                    if pair.len() == 2 {
                        let s = pair[0].as_u64()? as usize;
                        let e = pair[1].as_u64()? as usize;
                        slice_utf16_range(label, s, e)
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(pl) = p_label {
                    parameters.push(LspParameterInfo {
                        label: pl,
                        documentation: p_val.get("documentation").and_then(extract_markup_or_string),
                    });
                }
            }
        }
        signatures.push(LspSignatureInfo {
            label: label.to_string(),
            documentation,
            parameters,
        });
    }

    if signatures.is_empty() {
        return None;
    }

    let active_signature = result
        .get("activeSignature")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let active_signature = active_signature.min(signatures.len().saturating_sub(1));

    let active_parameter = result
        .get("activeParameter")
        .and_then(|v| v.as_u64())
        .or_else(|| {
            sig_arr
                .get(active_signature)
                .and_then(|s| s.get("activeParameter"))
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0) as usize;

    Some(LspSignatureHelp {
        signatures,
        active_signature,
        active_parameter,
    })
}

fn parse_single_text_edit(val: &Value) -> Option<LspTextEdit> {
    let range = val.get("range")?;
    let start = range.get("start")?;
    let end = range.get("end")?;
    let new_text = val.get("newText")?.as_str()?.to_string();
    Some(LspTextEdit {
        start_line_0: start.get("line")?.as_u64()? as usize,
        start_col_0: start.get("character")?.as_u64()? as usize,
        end_line_0: end.get("line")?.as_u64()? as usize,
        end_col_0: end.get("character")?.as_u64()? as usize,
        new_text,
    })
}

pub fn parse_text_edits_result(result: &Value) -> Vec<LspTextEdit> {
    if let Some(arr) = result.as_array() {
        arr.iter().filter_map(parse_single_text_edit).collect()
    } else if result.is_object() {
        parse_single_text_edit(result).into_iter().collect()
    } else {
        Vec::new()
    }
}

fn uri_str_to_path(uri_str: &str) -> Option<PathBuf> {
    if let Ok(uri) = Uri::from_str(uri_str) {
        if let Some(p) = file_url_to_path(&uri) {
            return Some(p);
        }
    }
    url::Url::parse(uri_str).ok()?.to_file_path().ok()
}

pub fn parse_workspace_edit_result(result: &Value) -> Option<LspWorkspaceEdit> {
    let obj = result.as_object()?;
    let mut grouped: BTreeMap<PathBuf, Vec<LspTextEdit>> = BTreeMap::new();

    if let Some(changes_obj) = obj.get("changes").and_then(|v| v.as_object()) {
        for (uri_str, edits_val) in changes_obj {
            if let Some(path) = uri_str_to_path(uri_str) {
                let edits = parse_text_edits_result(edits_val);
                if !edits.is_empty() {
                    grouped.entry(path).or_default().extend(edits);
                }
            }
        }
    }

    if let Some(doc_changes) = obj.get("documentChanges").and_then(|v| v.as_array()) {
        for entry in doc_changes {
            let Some(uri_str) = entry
                .get("textDocument")
                .and_then(|td| td.get("uri"))
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            let Some(edits_val) = entry.get("edits") else {
                continue;
            };
            if let Some(path) = uri_str_to_path(uri_str) {
                let edits = parse_text_edits_result(edits_val);
                if !edits.is_empty() {
                    grouped.entry(path).or_default().extend(edits);
                }
            }
        }
    }

    if grouped.is_empty() {
        return None;
    }

    Some(LspWorkspaceEdit {
        changes: grouped.into_iter().collect(),
    })
}

pub fn parse_code_actions_result(result: &Value) -> Vec<LspCodeAction> {
    let Some(arr) = result.as_array() else {
        return Vec::new();
    };
    let mut actions = Vec::new();
    for item in arr {
        let Some(title) = item.get("title").and_then(|v| v.as_str()) else {
            continue;
        };
        let kind = item
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("quickfix")
            .to_string();
        let is_preferred = item
            .get("isPreferred")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let edit = item.get("edit").and_then(parse_workspace_edit_result);
        actions.push(LspCodeAction {
            title: title.to_string(),
            kind,
            is_preferred,
            edit,
        });
    }
    actions.sort_by(|a, b| b.is_preferred.cmp(&a.is_preferred));
    actions
}

pub fn parse_inlay_hints_result(result: &Value) -> Vec<LspInlayHint> {
    let Some(arr) = result.as_array() else {
        return Vec::new();
    };
    let mut hints = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(pos) = item.get("position") else {
            continue;
        };
        let Some(line_0) = pos.get("line").and_then(|v| v.as_u64()).map(|n| n as usize) else {
            continue;
        };
        let Some(col_0) = pos
            .get("character")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
        else {
            continue;
        };
        let label = if let Some(s) = item.get("label").and_then(|v| v.as_str()) {
            s.to_string()
        } else if let Some(parts) = item.get("label").and_then(|v| v.as_array()) {
            let mut combined = String::new();
            for part in parts {
                if let Some(v) = part.get("value").and_then(|v| v.as_str()) {
                    combined.push_str(v);
                }
            }
            combined
        } else {
            continue;
        };
        if label.trim().is_empty() {
            continue;
        }
        let kind = match item.get("kind").and_then(|v| v.as_u64()) {
            Some(1) => LspInlayHintKind::Type,
            Some(2) => LspInlayHintKind::Parameter,
            _ => {
                if label.trim().ends_with(':') {
                    LspInlayHintKind::Parameter
                } else {
                    LspInlayHintKind::Type
                }
            }
        };
        hints.push(LspInlayHint {
            line_0,
            col_0,
            label,
            kind,
        });
    }
    hints.sort_by_key(|h| (h.line_0, h.col_0));
    hints
}

// ============================================================================
// Text Edit Application Utility
// ============================================================================

/// Computes line slices `(line_start_byte, content_end_byte)` for every line in `text`.
/// `content_end_byte` excludes trailing `\r\n` or `\n`.
fn compute_line_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let bytes = text.as_bytes();
    let mut line_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let content_end = if i > line_start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            spans.push((line_start, content_end));
            line_start = i + 1;
        }
        i += 1;
    }
    spans.push((line_start, bytes.len()));
    spans
}

fn line_char_col_to_byte(text: &str, spans: &[(usize, usize)], line_0: usize, col_0: usize) -> usize {
    if line_0 >= spans.len() {
        return text.len();
    }
    let (start, end) = spans[line_0];
    let slice = &text[start..end];
    let mut char_count = 0usize;
    for (byte_idx, _) in slice.char_indices() {
        if char_count == col_0 {
            return start + byte_idx;
        }
        char_count += 1;
    }
    end
}

/// Applies a set of `LspTextEdit`s to `text` safely by sorting in reverse document order
/// and mapping `(line_0, char_col_0)` coordinates to exact UTF-8 byte offsets.
pub fn apply_lsp_text_edits(text: &str, edits: &[LspTextEdit]) -> String {
    if edits.is_empty() {
        return text.to_string();
    }
    let spans = compute_line_spans(text);
    let mut resolved: Vec<(usize, usize, usize, &str)> = edits
        .iter()
        .enumerate()
        .map(|(idx, e)| {
            let mut s = line_char_col_to_byte(text, &spans, e.start_line_0, e.start_col_0);
            let mut end = line_char_col_to_byte(text, &spans, e.end_line_0, e.end_col_0);
            if s > end {
                std::mem::swap(&mut s, &mut end);
            }
            (s, end, idx, e.new_text.as_str())
        })
        .collect();

    // Sort in reverse document order (latest start byte first, then latest end byte, then reverse input order).
    resolved.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
    });

    let mut out = text.to_string();
    let mut last_start = usize::MAX;
    for (start, end, _, new_text) in resolved {
        if end > last_start || end > out.len() || start > end {
            continue;
        }
        out.replace_range(start..end, new_text);
        last_start = start;
    }
    out
}

// ============================================================================
// Built-in Instant Fallback Engines
// ============================================================================

fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

fn language_keywords(lang: LanguageId) -> &'static [&'static str] {
    match lang {
        LanguageId::Rust => &[
            "fn", "pub", "let", "mut", "const", "static", "struct", "enum", "trait", "impl",
            "for", "in", "while", "loop", "if", "else", "match", "return", "break", "continue",
            "use", "mod", "crate", "self", "Self", "super", "async", "await", "move", "ref",
            "type", "where", "unsafe", "extern", "as", "true", "false", "Some", "None", "Ok",
            "Err", "Vec", "String", "Option", "Result", "HashMap", "HashSet", "Box", "Arc",
            "Mutex", "println!", "format!", "vec!", "dbg!",
        ],
        LanguageId::TypeScript | LanguageId::JavaScript => &[
            "function", "const", "let", "var", "class", "interface", "type", "enum", "import",
            "export", "default", "from", "return", "if", "else", "switch", "case", "for", "while",
            "do", "break", "continue", "try", "catch", "finally", "throw", "new", "this", "super",
            "extends", "implements", "async", "await", "typeof", "instanceof", "void", "null",
            "undefined", "true", "false", "console", "Promise", "Array", "Record", "Partial",
            "Readonly", "Map", "Set",
        ],
        LanguageId::Vue | LanguageId::Svelte | LanguageId::Astro => &[
            "function", "const", "let", "var", "import", "export", "default", "from", "return",
            "if", "else", "for", "while", "async", "await", "true", "false", "null", "undefined",
            "ref", "reactive", "computed", "watch", "watchEffect", "onMounted", "onUnmounted",
            "defineProps", "defineEmits", "defineModel", "template", "script", "style", "console",
        ],
        LanguageId::Python => &[
            "def", "class", "import", "from", "as", "return", "yield", "if", "elif", "else",
            "for", "in", "while", "break", "continue", "pass", "try", "except", "finally",
            "raise", "with", "lambda", "async", "await", "and", "or", "not", "is", "None",
            "True", "False", "self", "print", "len", "range", "enumerate", "dict", "list",
            "set", "tuple", "str", "int", "float", "bool", "isinstance", "zip", "sorted",
        ],
        LanguageId::Java => &[
            "public", "private", "protected", "class", "interface", "enum", "record", "extends",
            "implements", "static", "final", "void", "return", "new", "this", "super", "if",
            "else", "switch", "case", "for", "while", "try", "catch", "finally", "throw",
            "throws", "import", "package", "boolean", "int", "long", "double", "String", "List",
            "Map", "Optional", "var", "true", "false", "null", "System",
        ],
        LanguageId::Go => &[
            "func", "package", "import", "type", "struct", "interface", "var", "const", "return",
            "if", "else", "switch", "case", "default", "for", "range", "go", "defer", "chan",
            "select", "map", "make", "new", "len", "cap", "append", "error", "nil", "true",
            "false", "string", "int", "bool", "byte", "any", "fmt",
        ],
        LanguageId::Kotlin => &[
            "fun", "val", "var", "class", "data", "object", "interface", "enum", "sealed",
            "when", "if", "else", "for", "while", "return", "import", "package", "private",
            "public", "internal", "override", "suspend", "true", "false", "null", "println",
        ],
        LanguageId::C | LanguageId::Cpp => &[
            "int", "void", "char", "float", "double", "bool", "auto", "const", "static",
            "struct", "class", "enum", "namespace", "template", "typename", "public", "private",
            "protected", "virtual", "override", "return", "if", "else", "for", "while", "switch",
            "case", "break", "continue", "include", "nullptr", "true", "false", "std",
        ],
        LanguageId::CSharp => &[
            "public", "private", "protected", "internal", "class", "struct", "record", "interface",
            "enum", "namespace", "using", "static", "readonly", "const", "var", "void", "async",
            "await", "return", "if", "else", "for", "foreach", "while", "switch", "try", "catch",
            "new", "this", "true", "false", "null", "string", "int", "bool", "Task",
        ],
        _ => &[
            "true", "false", "null", "if", "else", "for", "while", "return", "function", "const",
            "let",
        ],
    }
}

fn dot_member_suggestions(lang: LanguageId) -> &'static [(&'static str, LspCompletionKind, &'static str)] {
    match lang {
        LanguageId::Rust => &[
            ("len()", LspCompletionKind::Method, "fn len(&self) -> usize"),
            ("is_empty()", LspCompletionKind::Method, "fn is_empty(&self) -> bool"),
            ("iter()", LspCompletionKind::Method, "fn iter(&self) -> Iter<'_, T>"),
            ("into_iter()", LspCompletionKind::Method, "fn into_iter(self)"),
            ("iter_mut()", LspCompletionKind::Method, "fn iter_mut(&mut self)"),
            ("push(", LspCompletionKind::Method, "fn push(&mut self, value: T)"),
            ("pop()", LspCompletionKind::Method, "fn pop(&mut self) -> Option<T>"),
            ("clone()", LspCompletionKind::Method, "fn clone(&self) -> Self"),
            ("to_string()", LspCompletionKind::Method, "fn to_string(&self) -> String"),
            ("as_str()", LspCompletionKind::Method, "fn as_str(&self) -> &str"),
            ("unwrap()", LspCompletionKind::Method, "fn unwrap(self) -> T"),
            ("expect(", LspCompletionKind::Method, "fn expect(self, msg: &str) -> T"),
            ("unwrap_or(", LspCompletionKind::Method, "fn unwrap_or(self, default: T) -> T"),
            ("unwrap_or_default()", LspCompletionKind::Method, "fn unwrap_or_default(self) -> T"),
            ("map(", LspCompletionKind::Method, "fn map(self, f: F)"),
            ("filter(", LspCompletionKind::Method, "fn filter(self, predicate: P)"),
            ("collect()", LspCompletionKind::Method, "fn collect<B>(self) -> B"),
            ("is_some()", LspCompletionKind::Method, "fn is_some(&self) -> bool"),
            ("is_none()", LspCompletionKind::Method, "fn is_none(&self) -> bool"),
            ("is_ok()", LspCompletionKind::Method, "fn is_ok(&self) -> bool"),
            ("is_err()", LspCompletionKind::Method, "fn is_err(&self) -> bool"),
            ("contains(", LspCompletionKind::Method, "fn contains(&self, x: &T) -> bool"),
            ("insert(", LspCompletionKind::Method, "fn insert(&mut self, ...)"),
            ("remove(", LspCompletionKind::Method, "fn remove(&mut self, ...)"),
            ("get(", LspCompletionKind::Method, "fn get(&self, key) -> Option<&V>"),
            ("trim()", LspCompletionKind::Method, "fn trim(&self) -> &str"),
            ("split(", LspCompletionKind::Method, "fn split(&self, pat)"),
            ("starts_with(", LspCompletionKind::Method, "fn starts_with(&self, pat) -> bool"),
            ("ends_with(", LspCompletionKind::Method, "fn ends_with(&self, pat) -> bool"),
            ("replace(", LspCompletionKind::Method, "fn replace(&self, from, to) -> String"),
        ],
        LanguageId::TypeScript | LanguageId::JavaScript | LanguageId::Vue | LanguageId::Svelte | LanguageId::Astro => &[
            ("length", LspCompletionKind::Property, "number"),
            ("map(", LspCompletionKind::Method, "(callbackfn) => U[]"),
            ("filter(", LspCompletionKind::Method, "(predicate) => T[]"),
            ("forEach(", LspCompletionKind::Method, "(callbackfn) => void"),
            ("find(", LspCompletionKind::Method, "(predicate) => T | undefined"),
            ("reduce(", LspCompletionKind::Method, "(callbackfn, initialValue)"),
            ("push(", LspCompletionKind::Method, "(...items: T[]) => number"),
            ("pop()", LspCompletionKind::Method, "() => T | undefined"),
            ("includes(", LspCompletionKind::Method, "(searchElement) => boolean"),
            ("indexOf(", LspCompletionKind::Method, "(searchElement) => number"),
            ("slice(", LspCompletionKind::Method, "(start?, end?)"),
            ("join(", LspCompletionKind::Method, "(separator?) => string"),
            ("split(", LspCompletionKind::Method, "(separator) => string[]"),
            ("trim()", LspCompletionKind::Method, "() => string"),
            ("toString()", LspCompletionKind::Method, "() => string"),
            ("then(", LspCompletionKind::Method, "(onfulfilled) => Promise"),
            ("catch(", LspCompletionKind::Method, "(onrejected) => Promise"),
            ("log(", LspCompletionKind::Method, "(...data: any[]) => void"),
            ("error(", LspCompletionKind::Method, "(...data: any[]) => void"),
            ("warn(", LspCompletionKind::Method, "(...data: any[]) => void"),
        ],
        LanguageId::Python => &[
            ("append(", LspCompletionKind::Method, "(object) -> None"),
            ("extend(", LspCompletionKind::Method, "(iterable) -> None"),
            ("pop()", LspCompletionKind::Method, "() -> T"),
            ("keys()", LspCompletionKind::Method, "() -> dict_keys"),
            ("values()", LspCompletionKind::Method, "() -> dict_values"),
            ("items()", LspCompletionKind::Method, "() -> dict_items"),
            ("get(", LspCompletionKind::Method, "(key, default=None)"),
            ("strip()", LspCompletionKind::Method, "() -> str"),
            ("split(", LspCompletionKind::Method, "(sep=None) -> list[str]"),
            ("join(", LspCompletionKind::Method, "(iterable) -> str"),
            ("replace(", LspCompletionKind::Method, "(old, new) -> str"),
            ("startswith(", LspCompletionKind::Method, "(prefix) -> bool"),
            ("endswith(", LspCompletionKind::Method, "(suffix) -> bool"),
            ("format(", LspCompletionKind::Method, "(*args, **kwargs) -> str"),
            ("lower()", LspCompletionKind::Method, "() -> str"),
            ("upper()", LspCompletionKind::Method, "() -> str"),
        ],
        LanguageId::Java | LanguageId::Kotlin => &[
            ("length()", LspCompletionKind::Method, "int"),
            ("size()", LspCompletionKind::Method, "int"),
            ("isEmpty()", LspCompletionKind::Method, "boolean"),
            ("get(", LspCompletionKind::Method, "(index) -> T"),
            ("add(", LspCompletionKind::Method, "(element) -> boolean"),
            ("remove(", LspCompletionKind::Method, "(key)"),
            ("contains(", LspCompletionKind::Method, "(o) -> boolean"),
            ("stream()", LspCompletionKind::Method, "Stream<T>"),
            ("toString()", LspCompletionKind::Method, "String"),
            ("equals(", LspCompletionKind::Method, "(obj) -> boolean"),
            ("substring(", LspCompletionKind::Method, "(beginIndex, endIndex)"),
            ("trim()", LspCompletionKind::Method, "String"),
            ("split(", LspCompletionKind::Method, "(regex) -> String[]"),
            ("println(", LspCompletionKind::Method, "(x) -> void"),
        ],
        LanguageId::Go => &[
            ("String()", LspCompletionKind::Method, "func() string"),
            ("Error()", LspCompletionKind::Method, "func() string"),
            ("Close()", LspCompletionKind::Method, "func() error"),
            ("Println(", LspCompletionKind::Function, "func(a ...any) (int, error)"),
            ("Printf(", LspCompletionKind::Function, "func(format string, a ...any)"),
            ("Sprintf(", LspCompletionKind::Function, "func(format string, a ...any) string"),
        ],
        _ => &[],
    }
}

fn path_member_suggestions(lang: LanguageId) -> &'static [(&'static str, LspCompletionKind, &'static str)] {
    match lang {
        LanguageId::Rust => &[
            ("new(", LspCompletionKind::Function, "fn new(...) -> Self"),
            ("default()", LspCompletionKind::Function, "fn default() -> Self"),
            ("from(", LspCompletionKind::Function, "fn from(value) -> Self"),
            ("with_capacity(", LspCompletionKind::Function, "fn with_capacity(capacity: usize) -> Self"),
            ("Some(", LspCompletionKind::Enum, "Option::Some(T)"),
            ("None", LspCompletionKind::Enum, "Option::None"),
            ("Ok(", LspCompletionKind::Enum, "Result::Ok(T)"),
            ("Err(", LspCompletionKind::Enum, "Result::Err(E)"),
            ("sync", LspCompletionKind::Module, "module"),
            ("collections", LspCompletionKind::Module, "module"),
            ("path", LspCompletionKind::Module, "module"),
            ("fs", LspCompletionKind::Module, "module"),
            ("io", LspCompletionKind::Module, "module"),
        ],
        _ => &[
            ("new", LspCompletionKind::Function, "constructor"),
            ("default", LspCompletionKind::Function, "default"),
        ],
    }
}

fn fuzzy_match_score(candidate: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(100);
    }
    let cand_clean = candidate.trim_end_matches(&['(', ')'][..]);
    if cand_clean == query {
        return Some(600);
    }
    if cand_clean.starts_with(query) {
        return Some(500 - (cand_clean.len() as i32).min(80));
    }
    let cand_lower = cand_clean.to_ascii_lowercase();
    let query_lower = query.to_ascii_lowercase();
    if cand_lower == query_lower {
        return Some(460);
    }
    if cand_lower.starts_with(&query_lower) {
        return Some(420 - (cand_clean.len() as i32).min(80));
    }
    if let Some(pos) = cand_lower.find(&query_lower) {
        return Some(280 - (pos as i32 * 4).min(120));
    }
    // Subsequence fuzzy match
    let mut q_chars = query_lower.chars().peekable();
    for ch in cand_lower.chars() {
        if q_chars.peek() == Some(&ch) {
            q_chars.next();
        }
    }
    if q_chars.peek().is_none() {
        return Some(140 - (cand_clean.len() as i32).min(60));
    }
    None
}

fn extract_ident_after_prefix(line: &str, prefix: &str) -> Option<String> {
    let rest = line.strip_prefix(prefix)?.trim_start();
    let ident: String = rest.chars().take_while(|&c| is_ident_char(c)).collect();
    if ident.is_empty() || !ident.chars().next().is_some_and(is_ident_start) {
        None
    } else {
        Some(ident)
    }
}

fn scan_buffer_symbols(text: &str, lang: LanguageId) -> Vec<(String, LspCompletionKind, Option<String>)> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |name: String, kind: LspCompletionKind, detail: Option<String>| {
        if name.len() >= 2 && seen.insert(name.clone()) {
            out.push((name, kind, detail));
        }
    };

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
        {
            continue;
        }

        // Functions / methods
        for kw in [
            "pub async fn ",
            "pub(crate) async fn ",
            "pub fn ",
            "pub(crate) fn ",
            "async fn ",
            "fn ",
            "export async function ",
            "export function ",
            "async function ",
            "function ",
            "async def ",
            "def ",
            "func ",
        ] {
            if let Some(name) = extract_ident_after_prefix(trimmed, kw) {
                let kind = if trimmed.contains("&self")
                    || trimmed.contains("self,")
                    || trimmed.contains("(self)")
                    || trimmed.contains("self:")
                {
                    LspCompletionKind::Method
                } else {
                    LspCompletionKind::Function
                };
                push(name, kind, Some(trimmed.chars().take(72).collect()));
                break;
            }
        }

        // Structs / Classes / Enums / Modules / Constants
        for (kw, kind) in [
            ("pub struct ", LspCompletionKind::Struct),
            ("struct ", LspCompletionKind::Struct),
            ("pub enum ", LspCompletionKind::Enum),
            ("enum ", LspCompletionKind::Enum),
            ("pub trait ", LspCompletionKind::Class),
            ("trait ", LspCompletionKind::Class),
            ("export class ", LspCompletionKind::Class),
            ("public class ", LspCompletionKind::Class),
            ("class ", LspCompletionKind::Class),
            ("export interface ", LspCompletionKind::Class),
            ("interface ", LspCompletionKind::Class),
            ("pub mod ", LspCompletionKind::Module),
            ("mod ", LspCompletionKind::Module),
            ("pub const ", LspCompletionKind::Constant),
            ("const ", LspCompletionKind::Constant),
            ("pub static ", LspCompletionKind::Constant),
            ("static ", LspCompletionKind::Constant),
        ] {
            if let Some(name) = extract_ident_after_prefix(trimmed, kw) {
                let actual_kind = if kw == "const "
                    && matches!(
                        lang,
                        LanguageId::TypeScript
                            | LanguageId::JavaScript
                            | LanguageId::Vue
                            | LanguageId::Svelte
                    )
                    && !name.chars().all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit())
                {
                    LspCompletionKind::Variable
                } else {
                    kind
                };
                push(name, actual_kind, Some(trimmed.chars().take(72).collect()));
                break;
            }
        }

        // Local variable bindings
        for kw in ["let mut ", "let ", "var "] {
            if let Some(name) = extract_ident_after_prefix(trimmed, kw) {
                push(name, LspCompletionKind::Variable, Some("local".to_string()));
                break;
            }
        }

        // Struct / interface fields like `pub name: Type,` or `name: Type;`
        let field_candidate = trimmed.strip_prefix("pub ").unwrap_or(trimmed);
        if let Some((lhs, rhs)) = field_candidate.split_once(':') {
            let lhs_t = lhs.trim();
            if !lhs_t.is_empty()
                && lhs_t.chars().next().is_some_and(is_ident_start)
                && lhs_t.chars().all(is_ident_char)
                && !rhs.starts_with(':')
                && !matches!(lhs_t, "http" | "https" | "default" | "case")
            {
                let ty = rhs
                    .trim()
                    .trim_end_matches(&[',', ';', '{'][..])
                    .chars()
                    .take(40)
                    .collect::<String>();
                push(lhs_t.to_string(), LspCompletionKind::Field, Some(ty));
            }
        }
    }

    // Also harvest remaining identifier tokens from buffer
    let mut tok = String::new();
    for ch in text.chars() {
        if is_ident_char(ch) {
            tok.push(ch);
        } else {
            if tok.len() >= 2 && tok.chars().next().is_some_and(is_ident_start) {
                push(tok.clone(), LspCompletionKind::Variable, None);
            }
            tok.clear();
        }
    }
    if tok.len() >= 2 && tok.chars().next().is_some_and(is_ident_start) {
        push(tok, LspCompletionKind::Variable, None);
    }

    out
}

pub fn compute_fallback_completions(
    text: &str,
    lang: LanguageId,
    line_0: usize,
    col_0: usize,
    extra_symbols: &[String],
) -> Vec<LspCompletionItem> {
    let line = text.lines().nth(line_0).unwrap_or("");
    let prefix: String = line.chars().take(col_0).collect();

    // Extract partial identifier query at cursor
    let query_rev: String = prefix
        .chars()
        .rev()
        .take_while(|&c| is_ident_char(c))
        .collect();
    let query: String = query_rev.chars().rev().collect();
    let before_query = &prefix[..prefix.len() - query.len()];

    let path_access = before_query.ends_with("::");
    let member_access = !path_access && before_query.ends_with('.');

    let mut by_label: HashMap<String, LspCompletionItem> = HashMap::new();
    let mut insert_candidate = |item: LspCompletionItem| {
        match by_label.get(&item.label) {
            Some(existing) if existing.sort_score >= item.sort_score => {}
            _ => {
                by_label.insert(item.label.clone(), item);
            }
        }
    };

    let buffer_symbols = scan_buffer_symbols(text, lang);

    if member_access {
        for &(label, kind, detail) in dot_member_suggestions(lang) {
            if let Some(match_score) = fuzzy_match_score(label, &query) {
                insert_candidate(LspCompletionItem {
                    label: label.to_string(),
                    kind,
                    detail: Some(detail.to_string()),
                    documentation: None,
                    insert_text: label.to_string(),
                    sort_score: match_score + 80,
                });
            }
        }
        // Local fields and methods from buffer
        for (name, kind, detail) in &buffer_symbols {
            if matches!(
                kind,
                LspCompletionKind::Field | LspCompletionKind::Method | LspCompletionKind::Property
            ) {
                if let Some(match_score) = fuzzy_match_score(name, &query) {
                    insert_candidate(LspCompletionItem {
                        label: name.clone(),
                        kind: *kind,
                        detail: detail.clone(),
                        documentation: None,
                        insert_text: name.clone(),
                        sort_score: match_score + 95,
                    });
                }
            }
        }
    } else if path_access {
        for &(label, kind, detail) in path_member_suggestions(lang) {
            if let Some(match_score) = fuzzy_match_score(label, &query) {
                insert_candidate(LspCompletionItem {
                    label: label.to_string(),
                    kind,
                    detail: Some(detail.to_string()),
                    documentation: None,
                    insert_text: label.to_string(),
                    sort_score: match_score + 80,
                });
            }
        }
        for (name, kind, detail) in &buffer_symbols {
            if matches!(
                kind,
                LspCompletionKind::Function
                    | LspCompletionKind::Constant
                    | LspCompletionKind::Struct
                    | LspCompletionKind::Enum
                    | LspCompletionKind::Module
            ) {
                if let Some(match_score) = fuzzy_match_score(name, &query) {
                    insert_candidate(LspCompletionItem {
                        label: name.clone(),
                        kind: *kind,
                        detail: detail.clone(),
                        documentation: None,
                        insert_text: name.clone(),
                        sort_score: match_score + 90,
                    });
                }
            }
        }
    } else {
        // Count occurrences of query in text so we don't blindly echo a half-typed token
        // unless it appears elsewhere or is a real keyword/symbol.
        let query_occurrences = if query.len() >= 2 {
            count_identifier_occurrences(text, &query)
        } else {
            2
        };

        // 1. Language keywords
        for &kw in language_keywords(lang) {
            if let Some(match_score) = fuzzy_match_score(kw, &query) {
                let kind = if kw.ends_with('!') {
                    LspCompletionKind::Snippet
                } else if kw.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                    LspCompletionKind::Struct
                } else {
                    LspCompletionKind::Keyword
                };
                insert_candidate(LspCompletionItem {
                    label: kw.to_string(),
                    kind,
                    detail: Some("keyword".to_string()),
                    documentation: None,
                    insert_text: kw.to_string(),
                    sort_score: match_score + 50,
                });
            }
        }

        // 2. Local buffer symbols
        for (name, kind, detail) in &buffer_symbols {
            if name == &query && query_occurrences <= 1 {
                continue;
            }
            if let Some(match_score) = fuzzy_match_score(name, &query) {
                let kind_boost = match kind {
                    LspCompletionKind::Function | LspCompletionKind::Method => 75,
                    LspCompletionKind::Struct
                    | LspCompletionKind::Class
                    | LspCompletionKind::Enum => 70,
                    LspCompletionKind::Field | LspCompletionKind::Constant => 65,
                    _ => 60,
                };
                insert_candidate(LspCompletionItem {
                    label: name.clone(),
                    kind: *kind,
                    detail: detail.clone(),
                    documentation: None,
                    insert_text: name.clone(),
                    sort_score: match_score + kind_boost,
                });
            }
        }

        // 3. Extra workspace symbols
        for sym in extra_symbols {
            if sym.is_empty() {
                continue;
            }
            if let Some(match_score) = fuzzy_match_score(sym, &query) {
                let kind = if sym.chars().all(|c| c.is_ascii_uppercase() || c == '_' || c.is_ascii_digit()) {
                    LspCompletionKind::Constant
                } else if sym.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                    LspCompletionKind::Struct
                } else {
                    LspCompletionKind::Function
                };
                insert_candidate(LspCompletionItem {
                    label: sym.clone(),
                    kind,
                    detail: Some("workspace symbol".to_string()),
                    documentation: None,
                    insert_text: sym.clone(),
                    sort_score: match_score + 40,
                });
            }
        }
    }

    let mut results: Vec<LspCompletionItem> = by_label.into_values().collect();
    results.sort_by(|a, b| {
        b.sort_score
            .cmp(&a.sort_score)
            .then_with(|| a.label.len().cmp(&b.label.len()))
            .then_with(|| a.label.cmp(&b.label))
    });
    results.truncate(60);
    results
}

fn count_identifier_occurrences(text: &str, target: &str) -> usize {
    let mut count = 0usize;
    let mut tok = String::new();
    for ch in text.chars() {
        if is_ident_char(ch) {
            tok.push(ch);
        } else {
            if tok == target {
                count += 1;
            }
            tok.clear();
        }
    }
    if tok == target {
        count += 1;
    }
    count
}

// ----------------------------------------------------------------------------
// Fallback Signature Help
// ----------------------------------------------------------------------------

fn split_top_level_csv(params: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth_paren = 0usize;
    let mut depth_angle = 0usize;
    let mut depth_bracket = 0usize;
    let mut depth_brace = 0usize;
    let mut start = 0usize;
    let bytes = params.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth_paren += 1,
            b')' => depth_paren = depth_paren.saturating_sub(1),
            b'<' => depth_angle += 1,
            b'>' => {
                // Skip `->` arrow in Rust/TS types
                if i == 0 || bytes[i - 1] != b'-' {
                    depth_angle = depth_angle.saturating_sub(1);
                }
            }
            b'[' => depth_bracket += 1,
            b']' => depth_bracket = depth_bracket.saturating_sub(1),
            b'{' => depth_brace += 1,
            b'}' => depth_brace = depth_brace.saturating_sub(1),
            b',' if depth_paren == 0
                && depth_angle == 0
                && depth_bracket == 0
                && depth_brace == 0 =>
            {
                let seg = params[start..i].trim();
                if !seg.is_empty() {
                    out.push(seg.to_string());
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = params[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

fn find_enclosing_call(text: &str, line_0: usize, col_0: usize) -> Option<(String, bool, usize)> {
    let spans = compute_line_spans(text);
    let cursor_byte = line_char_col_to_byte(text, &spans, line_0, col_0);
    let window_start = cursor_byte.saturating_sub(2048);
    // Align window_start to UTF-8 char boundary
    let mut safe_start = window_start;
    while safe_start < cursor_byte && !text.is_char_boundary(safe_start) {
        safe_start += 1;
    }
    let before = &text[safe_start..cursor_byte];
    let chars: Vec<char> = before.chars().collect();

    let mut depth_paren = 0i32;
    let mut depth_bracket = 0i32;
    let mut depth_brace = 0i32;
    let mut comma_count = 0usize;
    let mut open_paren_idx: Option<usize> = None;

    let mut i = chars.len();
    while i > 0 {
        i -= 1;
        let ch = chars[i];
        // Skip string literals backwards (simple heuristic for double/single quotes)
        if ch == '"' {
            while i > 0 {
                i -= 1;
                if chars[i] == '"' && (i == 0 || chars[i - 1] != '\\') {
                    break;
                }
            }
            continue;
        }
        match ch {
            ')' => depth_paren += 1,
            ']' => depth_bracket += 1,
            '}' => depth_brace += 1,
            '[' => depth_bracket -= 1,
            '{' => {
                if depth_brace == 0 && depth_paren == 0 {
                    // Hit enclosing block start before any open call paren
                    return None;
                }
                depth_brace -= 1;
            }
            '(' => {
                if depth_paren == 0 {
                    open_paren_idx = Some(i);
                    break;
                }
                depth_paren -= 1;
            }
            ',' if depth_paren == 0 && depth_bracket == 0 && depth_brace == 0 => {
                comma_count += 1;
            }
            ';' if depth_paren == 0 && depth_bracket == 0 && depth_brace == 0 => {
                return None;
            }
            _ => {}
        }
    }

    let mut idx = open_paren_idx?;
    // Skip whitespace before '('
    while idx > 0 && chars[idx - 1].is_whitespace() {
        idx -= 1;
    }
    // Skip optional Rust turbofish `::<...>` or generic `<...>`
    if idx > 0 && chars[idx - 1] == '>' {
        let mut ang = 1i32;
        idx -= 1;
        while idx > 0 && ang > 0 {
            idx -= 1;
            if chars[idx] == '>' {
                ang += 1;
            } else if chars[idx] == '<' {
                ang -= 1;
            }
        }
        if idx >= 2 && chars[idx - 1] == ':' && chars[idx - 2] == ':' {
            idx -= 2;
        }
    }
    // Allow trailing `!` for Rust macros like `println!(`
    let mut name_rev = String::new();
    if idx > 0 && chars[idx - 1] == '!' {
        name_rev.push('!');
        idx -= 1;
    }
    while idx > 0 && is_ident_char(chars[idx - 1]) {
        idx -= 1;
        name_rev.push(chars[idx]);
    }
    if name_rev.is_empty() || name_rev == "!" {
        return None;
    }
    let callee: String = name_rev.chars().rev().collect();
    if matches!(
        callee.as_str(),
        "if" | "for" | "while" | "match" | "switch" | "catch" | "return" | "fn" | "def" | "function"
    ) {
        return None;
    }

    let is_method_call = idx > 0 && chars[idx - 1] == '.';
    Some((callee, is_method_call, comma_count))
}

fn find_declaration_signature_in_buffer(
    text: &str,
    callee: &str,
    is_method_call: bool,
) -> Option<LspSignatureInfo> {
    let patterns = [
        format!("fn {callee}("),
        format!("fn {callee}<"),
        format!("def {callee}("),
        format!("function {callee}("),
        format!("function {callee}<"),
        format!("func {callee}("),
        format!(" {callee}("),
    ];

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with('*') {
            continue;
        }
        let is_decl_line = trimmed.starts_with("fn ")
            || trimmed.starts_with("pub ")
            || trimmed.starts_with("async ")
            || trimmed.starts_with("def ")
            || trimmed.starts_with("function ")
            || trimmed.starts_with("export ")
            || trimmed.starts_with("func ")
            || trimmed.starts_with("public ")
            || trimmed.starts_with("private ")
            || trimmed.starts_with("protected ")
            || trimmed.starts_with("static ")
            || trimmed.contains(&format!("const {callee} ="))
            || trimmed.contains(&format!("let {callee} ="));
        if !is_decl_line {
            continue;
        }
        let matched = patterns.iter().any(|p| trimmed.contains(p.as_str()))
            || trimmed.starts_with(&format!("const {callee} ="))
            || trimmed.starts_with(&format!("let {callee} ="));
        if !matched {
            continue;
        }

        // Find parameter list `(...)` after callee name
        let Some(name_pos) = trimmed.find(callee) else {
            continue;
        };
        let after_name = &trimmed[name_pos + callee.len()..];
        let Some(open_p) = after_name.find('(') else {
            continue;
        };
        let params_start = &after_name[open_p + 1..];
        // Find matching ')' (handle single-line or multi-line fallback)
        let mut depth = 1usize;
        let mut close_idx = None;
        for (idx, ch) in params_start.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        close_idx = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        let params_raw = match close_idx {
            Some(c) => &params_start[..c],
            None => params_start,
        };
        let mut params = split_top_level_csv(params_raw);
        if is_method_call {
            if let Some(first) = params.first() {
                let f = first.trim();
                if f == "self"
                    || f == "&self"
                    || f == "&mut self"
                    || f == "mut self"
                    || f == "cls"
                    || f.starts_with("self:")
                {
                    params.remove(0);
                }
            }
        }

        let label = trimmed
            .trim_end_matches('{')
            .trim_end_matches(':')
            .trim()
            .to_string();
        let parameters = params
            .into_iter()
            .map(|p| LspParameterInfo {
                label: p,
                documentation: None,
            })
            .collect();
        return Some(LspSignatureInfo {
            label,
            documentation: Some("Defined in current buffer".to_string()),
            parameters,
        });
    }
    None
}

fn builtin_signature(lang: LanguageId, callee: &str) -> Option<LspSignatureInfo> {
    let spec: Option<(&str, &[&str], &str)> = match lang {
        LanguageId::Rust => match callee {
            "println!" => Some((
                "println!(fmt: &str, args...)",
                &["fmt: &str", "args..."],
                "Prints to the standard output, with a newline.",
            )),
            "format!" => Some((
                "format!(fmt: &str, args...) -> String",
                &["fmt: &str", "args..."],
                "Creates a String using interpolation of runtime expressions.",
            )),
            "assert_eq!" => Some((
                "assert_eq!(left, right, msg...)",
                &["left", "right", "msg..."],
                "Asserts that two expressions are equal.",
            )),
            "push" => Some((
                "fn push(&mut self, value: T)",
                &["value: T"],
                "Appends an element to the back of a collection.",
            )),
            "insert" => Some((
                "fn insert(&mut self, key: K, value: V) -> Option<V>",
                &["key: K", "value: V"],
                "Inserts a key-value pair into the collection.",
            )),
            "expect" => Some((
                "fn expect(self, msg: &str) -> T",
                &["msg: &str"],
                "Returns the contained value or panics with `msg`.",
            )),
            "unwrap_or" => Some((
                "fn unwrap_or(self, default: T) -> T",
                &["default: T"],
                "Returns the contained value or a provided default.",
            )),
            "replace" => Some((
                "fn replace(&self, from: P, to: &str) -> String",
                &["from: P", "to: &str"],
                "Replaces all matches of a pattern with another string.",
            )),
            "clamp" => Some((
                "fn clamp(self, min: Self, max: Self) -> Self",
                &["min: Self", "max: Self"],
                "Restrict a value to a certain interval.",
            )),
            _ => None,
        },
        LanguageId::TypeScript | LanguageId::JavaScript | LanguageId::Vue | LanguageId::Svelte => {
            match callee {
                "log" => Some((
                    "console.log(message?: any, ...optionalParams: any[]): void",
                    &["message?: any", "...optionalParams: any[]"],
                    "Outputs a message to the console.",
                )),
                "fetch" => Some((
                    "fetch(input: RequestInfo | URL, init?: RequestInit): Promise<Response>",
                    &["input: RequestInfo | URL", "init?: RequestInit"],
                    "Starts the process of fetching a resource from the network.",
                )),
                "setTimeout" => Some((
                    "setTimeout(handler: TimerHandler, timeout?: number, ...args: any[]): number",
                    &["handler: TimerHandler", "timeout?: number", "...args: any[]"],
                    "Sets a timer which executes a function once the timer expires.",
                )),
                "slice" => Some((
                    "slice(start?: number, end?: number)",
                    &["start?: number", "end?: number"],
                    "Returns a shallow copy of a portion of an array or string.",
                )),
                "replace" => Some((
                    "replace(searchValue: string | RegExp, replaceValue: string): string",
                    &["searchValue: string | RegExp", "replaceValue: string"],
                    "Replaces text in a string.",
                )),
                "parseInt" => Some((
                    "parseInt(string: string, radix?: number): number",
                    &["string: string", "radix?: number"],
                    "Converts a string to an integer.",
                )),
                _ => None,
            }
        }
        LanguageId::Python => match callee {
            "print" => Some((
                "print(*values, sep=' ', end='\\n', file=None, flush=False)",
                &["*values", "sep=' '", "end='\\n'", "file=None", "flush=False"],
                "Prints the values to a stream, or to sys.stdout by default.",
            )),
            "range" => Some((
                "range(start: int, stop: int, step: int = 1)",
                &["start: int", "stop: int", "step: int = 1"],
                "Returns an immutable sequence of numbers.",
            )),
            "open" => Some((
                "open(file, mode='r', encoding=None)",
                &["file", "mode='r'", "encoding=None"],
                "Open file and return a corresponding file object.",
            )),
            "isinstance" => Some((
                "isinstance(obj, class_or_tuple) -> bool",
                &["obj", "class_or_tuple"],
                "Return whether an object is an instance of a class.",
            )),
            "enumerate" => Some((
                "enumerate(iterable, start=0)",
                &["iterable", "start=0"],
                "Return an enumerate object.",
            )),
            _ => None,
        },
        LanguageId::Go => match callee {
            "Printf" => Some((
                "func Printf(format string, a ...any) (n int, err error)",
                &["format string", "a ...any"],
                "Formats according to a format specifier and writes to stdout.",
            )),
            "Sprintf" => Some((
                "func Sprintf(format string, a ...any) string",
                &["format string", "a ...any"],
                "Formats according to a format specifier and returns the string.",
            )),
            "append" => Some((
                "func append(slice []T, elems ...T) []T",
                &["slice []T", "elems ...T"],
                "Appends elements to the end of a slice.",
            )),
            _ => None,
        },
        LanguageId::Java => match callee {
            "println" => Some((
                "void println(Object x)",
                &["Object x"],
                "Prints an object and then terminates the line.",
            )),
            "substring" => Some((
                "String substring(int beginIndex, int endIndex)",
                &["int beginIndex", "int endIndex"],
                "Returns a string that is a substring of this string.",
            )),
            "format" => Some((
                "String format(String format, Object... args)",
                &["String format", "Object... args"],
                "Returns a formatted string using the specified format string and arguments.",
            )),
            _ => None,
        },
        _ => None,
    };

    spec.map(|(label, params, doc)| LspSignatureInfo {
        label: label.to_string(),
        documentation: Some(doc.to_string()),
        parameters: params
            .iter()
            .map(|p| LspParameterInfo {
                label: (*p).to_string(),
                documentation: None,
            })
            .collect(),
    })
}

pub fn compute_fallback_signature_help(
    text: &str,
    lang: LanguageId,
    line_0: usize,
    col_0: usize,
) -> Option<LspSignatureHelp> {
    let (callee, is_method_call, comma_count) = find_enclosing_call(text, line_0, col_0)?;
    let sig = find_declaration_signature_in_buffer(text, &callee, is_method_call)
        .or_else(|| builtin_signature(lang, &callee))?;

    let active_parameter = if sig.parameters.is_empty() {
        0
    } else {
        comma_count.min(sig.parameters.len().saturating_sub(1))
    };

    Some(LspSignatureHelp {
        signatures: vec![sig],
        active_signature: 0,
        active_parameter,
    })
}

// ----------------------------------------------------------------------------
// Fallback Code Actions
// ----------------------------------------------------------------------------

fn byte_to_char_col(line: &str, byte_idx: usize) -> usize {
    line[..byte_idx.min(line.len())].chars().count()
}

fn find_word_byte_offset(line: &str, word: &str) -> Option<usize> {
    let mut search_from = 0usize;
    while let Some(rel) = line[search_from..].find(word) {
        let start = search_from + rel;
        let end = start + word.len();
        let left_ok = start == 0
            || !line[..start]
                .chars()
                .next_back()
                .is_some_and(is_ident_char);
        let right_ok = end == line.len()
            || !line[end..].chars().next().is_some_and(is_ident_char);
        if left_ok && right_ok {
            return Some(start);
        }
        search_from = end;
    }
    None
}

fn extract_quoted_ident(msg: &str) -> Option<String> {
    for quote in ['`', '\''] {
        if let Some(s) = msg.find(quote) {
            let rest = &msg[s + 1..];
            if let Some(e) = rest.find(quote) {
                let candidate = &rest[..e];
                if !candidate.is_empty()
                    && candidate.chars().next().is_some_and(is_ident_start)
                    && candidate.chars().all(is_ident_char)
                {
                    return Some(candidate.to_string());
                }
            }
        }
    }
    None
}

fn strip_trailing_line_comment(line: &str, lang: LanguageId) -> &str {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut in_str: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let (byte_pos, ch) = chars[i];
        if let Some(q) = in_str {
            if ch == '\\' {
                i += 2;
                continue;
            }
            if ch == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        if ch == '"' || (ch == '\'' && lang != LanguageId::Rust) {
            in_str = Some(ch);
            i += 1;
            continue;
        }
        if lang == LanguageId::Python && ch == '#' {
            return &line[..byte_pos];
        }
        if lang != LanguageId::Python
            && ch == '/'
            && i + 1 < chars.len()
            && chars[i + 1].1 == '/'
        {
            return &line[..byte_pos];
        }
        i += 1;
    }
    line
}

pub fn compute_fallback_code_actions(
    path: &Path,
    text: &str,
    lang: LanguageId,
    line_0: usize,
    diagnostics: &[IdeDiagnostic],
) -> Vec<LspCodeAction> {
    let lines: Vec<&str> = text.lines().collect();
    let Some(&line) = lines.get(line_0) else {
        return Vec::new();
    };
    let line_1 = line_0 + 1;
    let line_char_len = line.chars().count();
    let trimmed = line.trim();
    let line_diags: Vec<&IdeDiagnostic> = diagnostics
        .iter()
        .filter(|d| d.line == line_1)
        .collect();

    let mut actions = Vec::new();
    let single_edit_action = |title: String,
                              kind: &str,
                              is_preferred: bool,
                              edit: LspTextEdit|
     -> LspCodeAction {
        LspCodeAction {
            title,
            kind: kind.to_string(),
            is_preferred,
            edit: Some(LspWorkspaceEdit {
                changes: vec![(path.to_path_buf(), vec![edit])],
            }),
        }
    };

    // 1. Prefix unused variable with `_`
    for d in &line_diags {
        let lower = d.message.to_ascii_lowercase();
        if lower.contains("unused variable") || lower.contains("is declared but") || lower.contains("unused") {
            let var_name = extract_quoted_ident(&d.message).or_else(|| {
                extract_ident_after_prefix(trimmed, "let mut ")
                    .or_else(|| extract_ident_after_prefix(trimmed, "let "))
                    .or_else(|| extract_ident_after_prefix(trimmed, "const "))
                    .or_else(|| extract_ident_after_prefix(trimmed, "var "))
            });
            if let Some(name) = var_name {
                if !name.starts_with('_') {
                    if let Some(byte_pos) = find_word_byte_offset(line, &name) {
                        let col = byte_to_char_col(line, byte_pos);
                        actions.push(single_edit_action(
                            format!("Prefix unused variable `{name}` with `_`"),
                            "quickfix",
                            true,
                            LspTextEdit {
                                start_line_0: line_0,
                                start_col_0: col,
                                end_line_0: line_0,
                                end_col_0: col,
                                new_text: "_".to_string(),
                            },
                        ));
                        break;
                    }
                }
            }
        }
    }

    // 2. Add missing semicolon on Rust/TS/JS/Java diagnostic
    if matches!(
        lang,
        LanguageId::Rust
            | LanguageId::TypeScript
            | LanguageId::JavaScript
            | LanguageId::Java
            | LanguageId::C
            | LanguageId::Cpp
            | LanguageId::CSharp
    ) {
        let needs_semi = line_diags.iter().any(|d| {
            let lower = d.message.to_ascii_lowercase();
            lower.contains("expected `;`")
                || lower.contains("expected ';'")
                || lower.contains("';' expected")
                || lower.contains("missing semicolon")
                || lower.contains("semicolon")
        });
        if needs_semi {
            let code_part = strip_trailing_line_comment(line, lang).trim_end();
            if !code_part.is_empty() && !code_part.ends_with(';') {
                let insert_col = code_part.chars().count();
                actions.push(single_edit_action(
                    "Add missing semicolon `;`".to_string(),
                    "quickfix",
                    true,
                    LspTextEdit {
                        start_line_0: line_0,
                        start_col_0: insert_col,
                        end_line_0: line_0,
                        end_col_0: insert_col,
                        new_text: ";".to_string(),
                    },
                ));
            }
        }
    }

    // 3. Replace `.unwrap()` with `.expect("...")`
    if let Some(byte_pos) = line.find(".unwrap()") {
        let start_col = byte_to_char_col(line, byte_pos);
        let end_col = start_col + ".unwrap()".chars().count();
        actions.push(single_edit_action(
            "Replace `.unwrap()` with `.expect(\"...\")`".to_string(),
            "quickfix",
            true,
            LspTextEdit {
                start_line_0: line_0,
                start_col_0: start_col,
                end_line_0: line_0,
                end_col_0: end_col,
                new_text: ".expect(\"expected value\")".to_string(),
            },
        ));
    }

    // 4. Replace `var ` with `const `
    if let Some(byte_pos) = find_word_byte_offset(line, "var") {
        if line[byte_pos..].starts_with("var ") {
            let start_col = byte_to_char_col(line, byte_pos);
            let end_col = start_col + 4;
            actions.push(single_edit_action(
                "Replace `var ` with `const `".to_string(),
                "quickfix",
                true,
                LspTextEdit {
                    start_line_0: line_0,
                    start_col_0: start_col,
                    end_line_0: line_0,
                    end_col_0: end_col,
                    new_text: "const ".to_string(),
                },
            ));
        }
    }

    // 5. Remove `TODO:` comment
    if line.to_ascii_uppercase().contains("TODO:") {
        let is_comment_only = trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with("/*");
        if is_comment_only {
            let edit = if line_0 + 1 < lines.len() {
                LspTextEdit {
                    start_line_0: line_0,
                    start_col_0: 0,
                    end_line_0: line_0 + 1,
                    end_col_0: 0,
                    new_text: String::new(),
                }
            } else {
                LspTextEdit {
                    start_line_0: line_0,
                    start_col_0: 0,
                    end_line_0: line_0,
                    end_col_0: line_char_len,
                    new_text: String::new(),
                }
            };
            actions.push(single_edit_action(
                "Remove `TODO:` comment".to_string(),
                "quickfix",
                false,
                edit,
            ));
        } else {
            let code_part = strip_trailing_line_comment(line, lang);
            if code_part.len() < line.len() {
                let start_col = code_part.trim_end().chars().count();
                actions.push(single_edit_action(
                    "Remove `TODO:` comment".to_string(),
                    "quickfix",
                    false,
                    LspTextEdit {
                        start_line_0: line_0,
                        start_col_0: start_col,
                        end_line_0: line_0,
                        end_col_0: line_char_len,
                        new_text: String::new(),
                    },
                ));
            }
        }
    }

    // 6. Wrap line with `dbg!(...)` / `console.log(...)`
    let is_wrappable = !trimmed.is_empty()
        && !trimmed.starts_with("//")
        && !trimmed.starts_with('#')
        && !trimmed.starts_with("/*")
        && !trimmed.starts_with('*')
        && !matches!(trimmed, "{" | "}" | "};" | ");")
        && !trimmed.starts_with("use ")
        && !trimmed.starts_with("import ")
        && !trimmed.starts_with("package ")
        && !trimmed.starts_with("pub fn ")
        && !trimmed.starts_with("fn ")
        && !trimmed.starts_with("struct ")
        && !trimmed.starts_with("pub struct ")
        && !trimmed.starts_with("enum ")
        && !trimmed.starts_with("pub enum ")
        && !trimmed.starts_with("class ");

    if is_wrappable {
        let indent_len = line.len() - line.trim_start().len();
        let indent = &line[..indent_len];
        let code_only = strip_trailing_line_comment(trimmed, lang).trim();
        let has_semi = code_only.ends_with(';');
        let expr = code_only.trim_end_matches(';').trim();

        match lang {
            LanguageId::Rust if !expr.is_empty() && !expr.starts_with("dbg!(") => {
                let new_line = if let Some(eq_idx) = expr.find('=') {
                    // `let x = expr` -> `let x = dbg!(expr);`
                    let lhs = expr[..=eq_idx].trim_end();
                    let rhs = expr[eq_idx + 1..].trim();
                    if !rhs.is_empty() && !expr[..eq_idx].contains("==") {
                        format!("{indent}{lhs} dbg!({rhs}){}", if has_semi { ";" } else { "" })
                    } else {
                        format!("{indent}dbg!({expr}){}", if has_semi { ";" } else { "" })
                    }
                } else {
                    format!("{indent}dbg!({expr}){}", if has_semi { ";" } else { "" })
                };
                actions.push(single_edit_action(
                    "Wrap line with `dbg!(...)`".to_string(),
                    "refactor.rewrite",
                    false,
                    LspTextEdit {
                        start_line_0: line_0,
                        start_col_0: 0,
                        end_line_0: line_0,
                        end_col_0: line_char_len,
                        new_text: new_line,
                    },
                ));
            }
            LanguageId::TypeScript
            | LanguageId::JavaScript
            | LanguageId::Vue
            | LanguageId::Svelte
            | LanguageId::Astro
                if !expr.is_empty() && !expr.starts_with("console.log(") =>
            {
                let new_line = format!(
                    "{indent}console.log({expr}){}",
                    if has_semi { ";" } else { "" }
                );
                actions.push(single_edit_action(
                    "Wrap line with `console.log(...)`".to_string(),
                    "refactor.rewrite",
                    false,
                    LspTextEdit {
                        start_line_0: line_0,
                        start_col_0: 0,
                        end_line_0: line_0,
                        end_col_0: line_char_len,
                        new_text: new_line,
                    },
                ));
            }
            _ => {}
        }
    }

    actions
}

// ----------------------------------------------------------------------------
// Fallback Inlay Hints
// ----------------------------------------------------------------------------

fn infer_rust_rhs_type(rhs_raw: &str) -> Option<String> {
    let rhs = rhs_raw.trim().trim_end_matches(';').trim();
    if rhs.is_empty() {
        return None;
    }
    if rhs == "true" || rhs == "false" {
        return Some(": bool".to_string());
    }
    if (rhs.starts_with('"') && rhs.ends_with('"'))
        || (rhs.starts_with("r#\"") && rhs.ends_with("\"#"))
    {
        return Some(": &str".to_string());
    }
    if rhs.starts_with('\'') && rhs.ends_with('\'') && rhs.chars().count() <= 4 {
        return Some(": char".to_string());
    }
    if rhs.starts_with("String::")
        || rhs.ends_with(".to_string()")
        || rhs.ends_with(".to_owned()")
        || rhs.starts_with("format!(")
    {
        return Some(": String".to_string());
    }
    if rhs.starts_with("vec![")
        || rhs.starts_with("Vec::")
        || rhs.ends_with(".collect()")
        || rhs.ends_with(".to_vec()")
    {
        return Some(": Vec<_>".to_string());
    }
    if rhs.starts_with("HashMap::") {
        return Some(": HashMap<_, _>".to_string());
    }
    if rhs.starts_with("HashSet::") {
        return Some(": HashSet<_>".to_string());
    }
    if rhs.starts_with("Some(") || rhs == "None" {
        return Some(": Option<_>".to_string());
    }
    if rhs.starts_with("Ok(") || rhs.starts_with("Err(") {
        return Some(": Result<_, _>".to_string());
    }
    if rhs.starts_with("PathBuf::") {
        return Some(": PathBuf".to_string());
    }
    // Numeric literals
    let num_body = rhs.trim_start_matches('-');
    if num_body.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        for suffix in [
            "usize", "isize", "u128", "i128", "u64", "i64", "u32", "i32", "u16", "i16", "u8",
            "i8", "f64", "f32",
        ] {
            if let Some(stem) = num_body.strip_suffix(suffix) {
                if !stem.is_empty()
                    && stem
                        .chars()
                        .all(|c| c.is_ascii_digit() || c == '_' || c == '.')
                {
                    return Some(format!(": {suffix}"));
                }
            }
        }
        if num_body
            .chars()
            .all(|c| c.is_ascii_digit() || c == '_' || c == '.')
        {
            if num_body.contains('.') {
                return Some(": f64".to_string());
            }
            return Some(": i32".to_string());
        }
        if (num_body.starts_with("0x") || num_body.starts_with("0b") || num_body.starts_with("0o"))
            && num_body[2..]
                .chars()
                .all(|c| c.is_ascii_hexdigit() || c == '_')
        {
            return Some(": i32".to_string());
        }
    }
    // Constructor like `MyStruct::new(...)` or `MyStruct { ... }`
    if rhs.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
        let ty: String = rhs.chars().take_while(|&c| is_ident_char(c)).collect();
        let rest = &rhs[ty.len()..];
        if rest.starts_with("::new(")
            || rest.starts_with("::default(")
            || rest.starts_with(" {")
            || rest.starts_with('{')
        {
            return Some(format!(": {ty}"));
        }
    }
    None
}

fn infer_ts_rhs_type(rhs_raw: &str) -> Option<String> {
    let rhs = rhs_raw.trim().trim_end_matches(';').trim();
    if rhs.is_empty() {
        return None;
    }
    if rhs == "true" || rhs == "false" {
        return Some(": boolean".to_string());
    }
    if (rhs.starts_with('"') && rhs.ends_with('"'))
        || (rhs.starts_with('\'') && rhs.ends_with('\''))
        || (rhs.starts_with('`') && rhs.ends_with('`'))
    {
        return Some(": string".to_string());
    }
    let num_body = rhs.trim_start_matches('-');
    if num_body.chars().next().is_some_and(|c| c.is_ascii_digit())
        && num_body
            .chars()
            .all(|c| c.is_ascii_digit() || c == '_' || c == '.')
    {
        return Some(": number".to_string());
    }
    if rhs.starts_with('[') && rhs.ends_with(']') {
        return Some(": any[]".to_string());
    }
    if let Some(after_new) = rhs.strip_prefix("new ") {
        let ty: String = after_new.chars().take_while(|&c| is_ident_char(c)).collect();
        if !ty.is_empty() {
            return Some(format!(": {ty}"));
        }
    }
    None
}

fn collect_local_function_param_names(text: &str) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        let mut after_kw: Option<&str> = None;
        for kw in [
            "pub async fn ",
            "pub(crate) async fn ",
            "pub fn ",
            "pub(crate) fn ",
            "async fn ",
            "fn ",
            "export async function ",
            "export function ",
            "async function ",
            "function ",
            "async def ",
            "def ",
            "func ",
        ] {
            if let Some(rest) = trimmed.strip_prefix(kw) {
                after_kw = Some(rest);
                break;
            }
        }
        let Some(rest) = after_kw else {
            continue;
        };
        let fn_name: String = rest.chars().take_while(|&c| is_ident_char(c)).collect();
        if fn_name.is_empty() {
            continue;
        }
        let after_name = &rest[fn_name.len()..];
        let Some(open_p) = after_name.find('(') else {
            continue;
        };
        let params_part = &after_name[open_p + 1..];
        let mut depth = 1usize;
        let mut close_p = None;
        for (idx, ch) in params_part.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        close_p = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(close_idx) = close_p else {
            continue;
        };
        let raw_params = split_top_level_csv(&params_part[..close_idx]);
        let mut names = Vec::new();
        for p in raw_params {
            let clean = p.trim();
            if clean == "self"
                || clean == "&self"
                || clean == "&mut self"
                || clean == "mut self"
                || clean == "cls"
                || clean.starts_with("self:")
            {
                continue;
            }
            // Extract identifier name from `mut x: Type`, `x: Type`, `x = default`, or `Type x`
            let before_colon = clean.split(':').next().unwrap_or(clean).trim();
            let before_eq = before_colon.split('=').next().unwrap_or(before_colon).trim();
            let param_ident = before_eq
                .strip_prefix("mut ")
                .unwrap_or(before_eq)
                .trim_start_matches(&['*', '&', '.'][..])
                .split_whitespace()
                .last()
                .unwrap_or("");
            if !param_ident.is_empty()
                && param_ident != "_"
                && param_ident.chars().next().is_some_and(is_ident_start)
                && param_ident.chars().all(is_ident_char)
            {
                names.push(param_ident.to_string());
            }
        }
        if !names.is_empty() {
            map.entry(fn_name).or_insert(names);
        }
    }
    map
}

fn find_call_arguments_with_cols(line: &str, open_paren_byte: usize) -> Vec<(usize, &str)> {
    let mut args = Vec::new();
    let bytes = line.as_bytes();
    let mut depth_p = 1usize;
    let mut depth_b = 0usize;
    let mut depth_c = 0usize;
    let mut in_str: Option<u8> = None;
    let mut arg_start = open_paren_byte + 1;
    let mut i = open_paren_byte + 1;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_str {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = Some(b);
            i += 1;
            continue;
        }
        match b {
            b'(' => depth_p += 1,
            b')' => {
                depth_p -= 1;
                if depth_p == 0 {
                    let seg = &line[arg_start..i];
                    let leading_ws = seg.len() - seg.trim_start().len();
                    let trimmed = seg.trim();
                    if !trimmed.is_empty() {
                        args.push((byte_to_char_col(line, arg_start + leading_ws), trimmed));
                    }
                    break;
                }
            }
            b'[' => depth_b += 1,
            b']' => depth_b = depth_b.saturating_sub(1),
            b'{' => depth_c += 1,
            b'}' => depth_c = depth_c.saturating_sub(1),
            b',' if depth_p == 1 && depth_b == 0 && depth_c == 0 => {
                let seg = &line[arg_start..i];
                let leading_ws = seg.len() - seg.trim_start().len();
                let trimmed = seg.trim();
                if !trimmed.is_empty() {
                    args.push((byte_to_char_col(line, arg_start + leading_ws), trimmed));
                }
                arg_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    args
}

pub fn compute_fallback_inlay_hints(
    text: &str,
    lang: LanguageId,
    start_line_0: usize,
    end_line_0: usize,
) -> Vec<LspInlayHint> {
    let mut hints = Vec::new();
    let fn_params = collect_local_function_param_names(text);

    for (line_0, raw_line) in text.lines().enumerate() {
        if line_0 < start_line_0 || line_0 > end_line_0 {
            continue;
        }
        let code_line = strip_trailing_line_comment(raw_line, lang);
        let trimmed = code_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // 1. Variable type inlay hints (`let x = ...` / `const x = ...`)
        match lang {
            LanguageId::Rust => {
                let binding_rest = trimmed
                    .strip_prefix("let mut ")
                    .or_else(|| trimmed.strip_prefix("let "));
                if let Some(rest) = binding_rest {
                    if let Some((lhs, rhs)) = rest.split_once('=') {
                        // Skip explicit type annotations (`let x: T = ...`) and `==`
                        if !lhs.contains(':') && !rhs.starts_with('=') {
                            let ident = lhs.trim();
                            if !ident.is_empty()
                                && ident != "_"
                                && ident.chars().next().is_some_and(is_ident_start)
                                && ident.chars().all(is_ident_char)
                            {
                                if let Some(ty_label) = infer_rust_rhs_type(rhs) {
                                    if let Some(byte_pos) = find_word_byte_offset(code_line, ident) {
                                        let col_0 = byte_to_char_col(code_line, byte_pos)
                                            + ident.chars().count();
                                        hints.push(LspInlayHint {
                                            line_0,
                                            col_0,
                                            label: ty_label,
                                            kind: LspInlayHintKind::Type,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            LanguageId::TypeScript
            | LanguageId::JavaScript
            | LanguageId::Vue
            | LanguageId::Svelte
            | LanguageId::Astro => {
                let binding_rest = trimmed
                    .strip_prefix("const ")
                    .or_else(|| trimmed.strip_prefix("let "));
                if let Some(rest) = binding_rest {
                    if let Some((lhs, rhs)) = rest.split_once('=') {
                        if !lhs.contains(':') && !rhs.starts_with('=') {
                            let ident = lhs.trim();
                            if !ident.is_empty()
                                && ident.chars().next().is_some_and(is_ident_start)
                                && ident.chars().all(is_ident_char)
                            {
                                if let Some(ty_label) = infer_ts_rhs_type(rhs) {
                                    if let Some(byte_pos) = find_word_byte_offset(code_line, ident) {
                                        let col_0 = byte_to_char_col(code_line, byte_pos)
                                            + ident.chars().count();
                                        hints.push(LspInlayHint {
                                            line_0,
                                            col_0,
                                            label: ty_label,
                                            kind: LspInlayHintKind::Type,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        // 2. Parameter name hints for calls to functions defined in the same file
        let is_fn_decl = trimmed.starts_with("fn ")
            || trimmed.starts_with("pub fn ")
            || trimmed.starts_with("pub(crate) fn ")
            || trimmed.starts_with("async fn ")
            || trimmed.starts_with("pub async fn ")
            || trimmed.starts_with("def ")
            || trimmed.starts_with("async def ")
            || trimmed.starts_with("function ")
            || trimmed.starts_with("export function ")
            || trimmed.starts_with("async function ")
            || trimmed.starts_with("func ");

        if !is_fn_decl && !fn_params.is_empty() {
            let bytes = code_line.as_bytes();
            let mut i = 0usize;
            let mut in_str: Option<u8> = None;
            while i < bytes.len() {
                let b = bytes[i];
                if let Some(q) = in_str {
                    if b == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b == q {
                        in_str = None;
                    }
                    i += 1;
                    continue;
                }
                if b == b'"' {
                    in_str = Some(b);
                    i += 1;
                    continue;
                }
                if b == b'(' {
                    // Extract identifier immediately before '('
                    let mut end_ident = i;
                    while end_ident > 0 && bytes[end_ident - 1].is_ascii_whitespace() {
                        end_ident -= 1;
                    }
                    let mut start_ident = end_ident;
                    while start_ident > 0
                        && (bytes[start_ident - 1].is_ascii_alphanumeric()
                            || bytes[start_ident - 1] == b'_')
                    {
                        start_ident -= 1;
                    }
                    if start_ident < end_ident {
                        let callee = &code_line[start_ident..end_ident];
                        if let Some(param_names) = fn_params.get(callee) {
                            let args = find_call_arguments_with_cols(code_line, i);
                            for (arg_idx, (arg_col_0, arg_expr)) in args.into_iter().enumerate() {
                                if let Some(param_name) = param_names.get(arg_idx) {
                                    // Avoid redundant hint when argument already matches parameter name
                                    let clean_arg = arg_expr
                                        .trim_start_matches('&')
                                        .trim_start_matches("mut ")
                                        .trim();
                                    if clean_arg == param_name
                                        || arg_expr.starts_with(&format!("{param_name}="))
                                        || arg_expr.starts_with(&format!("{param_name} ="))
                                    {
                                        continue;
                                    }
                                    hints.push(LspInlayHint {
                                        line_0,
                                        col_0: arg_col_0,
                                        label: format!("{param_name}:"),
                                        kind: LspInlayHintKind::Parameter,
                                    });
                                }
                            }
                        }
                    }
                }
                i += 1;
            }
        }
    }

    hints.sort_by_key(|h| (h.line_0, h.col_0));
    hints
}

// ============================================================================
// External Formatter Runner
// ============================================================================

pub fn format_source_with_external_formatter(
    path: &Path,
    lang: LanguageId,
    text: &str,
    tab_size: usize,
    use_tabs: bool,
) -> Result<(String, String)> {
    let tab_width = tab_size.max(1);
    let path_str = path.to_string_lossy().to_string();

    let (formatter_name, candidates, args): (&str, &[&str], Vec<String>) = match lang {
        LanguageId::Rust => {
            let mut a = vec!["--edition".to_string(), "2021".to_string()];
            if tab_width != 4 || use_tabs {
                a.push("--config".to_string());
                a.push(format!("tab_spaces={tab_width},hard_tabs={use_tabs}"));
            }
            ("rustfmt", &["rustfmt.exe", "rustfmt"][..], a)
        }
        LanguageId::TypeScript
        | LanguageId::JavaScript
        | LanguageId::Vue
        | LanguageId::Svelte
        | LanguageId::Astro
        | LanguageId::Html
        | LanguageId::Css
        | LanguageId::Json
        | LanguageId::Markdown
        | LanguageId::Yaml => {
            let mut a = vec![
                "--stdin-filepath".to_string(),
                path_str,
                "--tab-width".to_string(),
                tab_width.to_string(),
            ];
            if use_tabs {
                a.push("--use-tabs".to_string());
            }
            (
                "prettier",
                &["prettier.cmd", "prettier.exe", "prettier"][..],
                a,
            )
        }
        LanguageId::Python => (
            "ruff format",
            &["ruff.exe", "ruff"][..],
            vec![
                "format".to_string(),
                "--stdin-filename".to_string(),
                path_str,
                "-".to_string(),
            ],
        ),
        LanguageId::Go => ("gofmt", &["gofmt.exe", "gofmt"][..], Vec::new()),
        LanguageId::C | LanguageId::Cpp | LanguageId::Java | LanguageId::CSharp => (
            "clang-format",
            &["clang-format.exe", "clang-format"][..],
            vec![format!("--assume-filename={path_str}")],
        ),
        _ => {
            return Err(anyhow!(
                "No external formatter configured for language {:?}",
                lang
            ));
        }
    };

    let bin_path = candidates
        .iter()
        .find_map(|c| find_executable_in_path(c))
        .ok_or_else(|| anyhow!("External formatter `{formatter_name}` not found in PATH"))?;

    #[cfg(target_os = "windows")]
    let mut cmd = {
        let ext = bin_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "cmd" || ext == "bat" {
            let mut c = Command::new("cmd.exe");
            c.arg("/C").arg(&bin_path).args(&args);
            c
        } else {
            let mut c = Command::new(&bin_path);
            c.args(&args);
            c
        }
    };
    #[cfg(not(target_os = "windows"))]
    let mut cmd = {
        let mut c = Command::new(&bin_path);
        c.args(&args);
        c
    };

    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow!("Failed to launch `{formatter_name}`: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        let input_bytes = text.as_bytes().to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input_bytes);
        });
    }

    let output = child
        .wait_with_output()
        .map_err(|e| anyhow!("Failed waiting for `{formatter_name}`: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(anyhow!(
            "`{formatter_name}` exited with status {}: {}",
            output.status,
            stderr
        ));
    }

    let formatted = String::from_utf8_lossy(&output.stdout).to_string();
    Ok((formatted, formatter_name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DiagnosticSeverityLevel;
    use serde_json::json;

    #[test]
    fn test_completion_kind_and_parse_completion_result() {
        assert_eq!(LspCompletionKind::from_lsp_kind(Some(2)), LspCompletionKind::Method);
        assert_eq!(LspCompletionKind::from_lsp_kind(Some(3)), LspCompletionKind::Function);
        assert_eq!(LspCompletionKind::from_lsp_kind(Some(14)), LspCompletionKind::Keyword);
        assert_eq!(LspCompletionKind::from_lsp_kind(Some(22)), LspCompletionKind::Struct);
        assert_eq!(LspCompletionKind::from_lsp_kind(None), LspCompletionKind::Variable);
        assert_eq!(LspCompletionKind::Function.badge(), "fn");
        assert_eq!(LspCompletionKind::Keyword.badge(), "kw");

        let list_payload = json!({
            "isIncomplete": false,
            "items": [
                {
                    "label": "beta",
                    "kind": 3,
                    "detail": "fn beta()",
                    "documentation": { "kind": "markdown", "value": "Beta docs" },
                    "insertText": "beta(${1:arg})$0"
                },
                {
                    "label": "alpha",
                    "kind": 2,
                    "preselect": true,
                    "textEdit": { "newText": "alpha()" }
                }
            ]
        });
        let parsed = parse_completion_result(&list_payload);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].label, "alpha");
        assert_eq!(parsed[0].kind, LspCompletionKind::Method);
        assert_eq!(parsed[0].insert_text, "alpha()");
        assert!(parsed[0].sort_score > parsed[1].sort_score);
        assert_eq!(parsed[1].label, "beta");
        assert_eq!(parsed[1].insert_text, "beta(arg)");
        assert_eq!(parsed[1].documentation.as_deref(), Some("Beta docs"));

        // Plain array payload
        let arr_payload = json!([{ "label": "gamma", "kind": 21 }]);
        let parsed2 = parse_completion_result(&arr_payload);
        assert_eq!(parsed2.len(), 1);
        assert_eq!(parsed2[0].kind, LspCompletionKind::Constant);
    }

    #[test]
    fn test_parse_signature_help_result() {
        let payload = json!({
            "signatures": [
                {
                    "label": "fn add(left: i32, right: i32) -> i32",
                    "documentation": "Adds two numbers",
                    "parameters": [
                        { "label": "left: i32", "documentation": "LHS" },
                        { "label": [18, 28] }
                    ]
                }
            ],
            "activeSignature": 0,
            "activeParameter": 1
        });
        let help = parse_signature_help_result(&payload).unwrap();
        assert_eq!(help.active_signature, 0);
        assert_eq!(help.active_parameter, 1);
        assert_eq!(help.signatures.len(), 1);
        assert_eq!(help.signatures[0].parameters.len(), 2);
        assert_eq!(help.signatures[0].parameters[0].label, "left: i32");
        assert_eq!(help.signatures[0].parameters[1].label, "right: i32");
    }

    #[test]
    fn test_parse_workspace_edit_code_actions_and_inlay_hints() {
        let ws_changes = json!({
            "changes": {
                "file:///D:/work/demo/src/lib.rs": [
                    {
                        "range": {
                            "start": { "line": 2, "character": 4 },
                            "end": { "line": 2, "character": 7 }
                        },
                        "newText": "bar"
                    }
                ]
            }
        });
        let ws = parse_workspace_edit_result(&ws_changes).unwrap();
        assert_eq!(ws.changes.len(), 1);
        assert!(ws.changes[0].0.to_string_lossy().ends_with("lib.rs"));
        assert_eq!(ws.changes[0].1[0].new_text, "bar");

        let ws_doc_changes = json!({
            "documentChanges": [
                {
                    "textDocument": { "uri": "file:///D:/work/demo/src/main.rs", "version": 1 },
                    "edits": [
                        {
                            "range": {
                                "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 3 }
                            },
                            "newText": "pub"
                        }
                    ]
                }
            ]
        });
        let ws2 = parse_workspace_edit_result(&ws_doc_changes).unwrap();
        assert_eq!(ws2.changes.len(), 1);
        assert_eq!(ws2.changes[0].1[0].new_text, "pub");

        let actions_val = json!([
            { "title": "Secondary action", "kind": "refactor", "isPreferred": false },
            {
                "title": "Primary fix",
                "kind": "quickfix",
                "isPreferred": true,
                "edit": ws_changes
            }
        ]);
        let actions = parse_code_actions_result(&actions_val);
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].title, "Primary fix");
        assert!(actions[0].is_preferred);
        assert!(actions[0].edit.is_some());

        let hints_val = json!([
            {
                "position": { "line": 5, "character": 10 },
                "label": [{ "value": ": " }, { "value": "String" }],
                "kind": 1
            },
            {
                "position": { "line": 2, "character": 8 },
                "label": "count:",
                "kind": 2
            }
        ]);
        let hints = parse_inlay_hints_result(&hints_val);
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[0].line_0, 2);
        assert_eq!(hints[0].kind, LspInlayHintKind::Parameter);
        assert_eq!(hints[1].line_0, 5);
        assert_eq!(hints[1].label, ": String");
        assert_eq!(hints[1].kind, LspInlayHintKind::Type);
    }

    #[test]
    fn test_apply_lsp_text_edits_reverse_order_and_utf8() {
        let src = "let 你好 = foo;\r\nlet b = foo + 1;\r\n";
        // Intentionally unsorted edits
        let edits = vec![
            LspTextEdit {
                start_line_0: 0,
                start_col_0: 9,
                end_line_0: 0,
                end_col_0: 12,
                new_text: "bar".to_string(),
            },
            LspTextEdit {
                start_line_0: 1,
                start_col_0: 8,
                end_line_0: 1,
                end_col_0: 11,
                new_text: "bar_long".to_string(),
            },
        ];
        let applied = apply_lsp_text_edits(src, &edits);
        assert_eq!(applied, "let 你好 = bar;\r\nlet b = bar_long + 1;\r\n");

        // Multi-line replacement
        let multi = "line0\nline1\nline2\n";
        let multi_edit = vec![LspTextEdit {
            start_line_0: 0,
            start_col_0: 4,
            end_line_0: 2,
            end_col_0: 4,
            new_text: "_merged_".to_string(),
        }];
        assert_eq!(apply_lsp_text_edits(multi, &multi_edit), "line_merged_2\n");
    }

    #[test]
    fn test_fallback_completions() {
        let rust_src = r#"
struct Config {
    pub max_retries: usize,
}
fn compute_total(value: i32) -> i32 { value * 2 }
fn main() {
    let cfg = Config { max_retries: 3 };
    let res = comp
    cfg.max
    Vec::wi
}
"#;
        let extra = vec!["compare_versions".to_string(), "OtherType".to_string()];

        // Prefix completion: local fn + extra workspace symbol
        let items = compute_fallback_completions(rust_src, LanguageId::Rust, 7, 18, &extra);
        assert!(items.iter().any(|i| i.label == "compute_total"));
        assert!(items.iter().any(|i| i.label == "compare_versions"));
        assert_eq!(items[0].label, "compute_total");

        // Dot member completion: local struct field + Rust std methods
        let dot_items = compute_fallback_completions(rust_src, LanguageId::Rust, 8, 11, &[]);
        assert!(dot_items.iter().any(|i| i.label == "max_retries"));

        // Path `::` completion
        let path_items = compute_fallback_completions(rust_src, LanguageId::Rust, 9, 11, &[]);
        assert!(path_items.iter().any(|i| i.label == "with_capacity("));
    }

    #[test]
    fn test_fallback_signature_help() {
        let rust_src = r#"
fn connect_server(host: &str, port: u16, tls: bool) -> bool { true }
impl Client {
    fn send_packet(&self, kind: u8, payload: &[u8]) {}
}
fn main() {
    connect_server("localhost", 8080, 
    client.send_packet(1, 
    println!("hi {}", 
}
"#;
        let help1 = compute_fallback_signature_help(rust_src, LanguageId::Rust, 6, 38).unwrap();
        assert_eq!(help1.active_parameter, 2);
        assert_eq!(help1.signatures[0].parameters.len(), 3);
        assert_eq!(help1.signatures[0].parameters[2].label, "tls: bool");

        // Method call skips `&self`
        let help2 = compute_fallback_signature_help(rust_src, LanguageId::Rust, 7, 26).unwrap();
        assert_eq!(help2.active_parameter, 1);
        assert_eq!(help2.signatures[0].parameters.len(), 2);
        assert_eq!(help2.signatures[0].parameters[1].label, "payload: &[u8]");

        // Builtin macro fallback
        let help3 = compute_fallback_signature_help(rust_src, LanguageId::Rust, 8, 22).unwrap();
        assert_eq!(help3.active_parameter, 1);
        assert!(help3.signatures[0].label.contains("println!"));
    }

    #[test]
    fn test_fallback_code_actions() {
        let path = Path::new("src/main.rs");
        let rust_src = "let unused_val = get_opt().unwrap() // TODO: fix\n";
        let diags = vec![
            IdeDiagnostic {
                file_path: path.to_path_buf(),
                line: 1,
                column: 5,
                severity: DiagnosticSeverityLevel::Warning,
                message: "unused variable: `unused_val`".to_string(),
                source: "rustc".to_string(),
                quick_fix_suggestion: None,
            },
            IdeDiagnostic {
                file_path: path.to_path_buf(),
                line: 1,
                column: 36,
                severity: DiagnosticSeverityLevel::Error,
                message: "expected `;`".to_string(),
                source: "rustc".to_string(),
                quick_fix_suggestion: None,
            },
        ];

        let actions = compute_fallback_code_actions(path, rust_src, LanguageId::Rust, 0, &diags);
        assert!(actions.iter().any(|a| a.title.contains("Prefix unused variable")));
        assert!(actions.iter().any(|a| a.title.contains("Add missing semicolon")));
        assert!(actions.iter().any(|a| a.title.contains(".expect(")));
        assert!(actions.iter().any(|a| a.title.contains("TODO:")));
        assert!(actions.iter().any(|a| a.title.contains("dbg!")));

        // Apply unused var fix and verify result
        let prefix_action = actions
            .iter()
            .find(|a| a.title.contains("Prefix unused variable"))
            .unwrap();
        let edits = &prefix_action.edit.as_ref().unwrap().changes[0].1;
        let fixed = apply_lsp_text_edits(rust_src, edits);
        assert!(fixed.starts_with("let _unused_val ="));

        // Apply missing semicolon fix and verify `;` placed before comment
        let semi_action = actions
            .iter()
            .find(|a| a.title.contains("Add missing semicolon"))
            .unwrap();
        let semi_fixed =
            apply_lsp_text_edits(rust_src, &semi_action.edit.as_ref().unwrap().changes[0].1);
        assert!(semi_fixed.contains(".unwrap(); // TODO: fix"));

        // JS `var ` -> `const ` and `console.log`
        let js_path = Path::new("src/app.js");
        let js_src = "var count = 1;\n";
        let js_actions =
            compute_fallback_code_actions(js_path, js_src, LanguageId::JavaScript, 0, &[]);
        let var_fix = js_actions
            .iter()
            .find(|a| a.title.contains("const "))
            .unwrap();
        let js_fixed =
            apply_lsp_text_edits(js_src, &var_fix.edit.as_ref().unwrap().changes[0].1);
        assert_eq!(js_fixed, "const count = 1;\n");
        assert!(js_actions.iter().any(|a| a.title.contains("console.log")));
    }

    #[test]
    fn test_fallback_inlay_hints() {
        let rust_src = r#"fn compute(width: i32, height: i32) -> i32 { width * height }
fn main() {
    let name = String::from("ide");
    let items = vec![1, 2, 3];
    let flag = true;
    let count = 42;
    let ratio = 3.14;
    let greeting = "hello";
    let explicit: i64 = 10;
    let area = compute(10, 20);
}
"#;
        let hints = compute_fallback_inlay_hints(rust_src, LanguageId::Rust, 0, 20);
        assert!(hints.iter().any(|h| h.line_0 == 2 && h.label == ": String" && h.kind == LspInlayHintKind::Type));
        assert!(hints.iter().any(|h| h.line_0 == 3 && h.label == ": Vec<_>" && h.kind == LspInlayHintKind::Type));
        assert!(hints.iter().any(|h| h.line_0 == 4 && h.label == ": bool"));
        assert!(hints.iter().any(|h| h.line_0 == 5 && h.label == ": i32"));
        assert!(hints.iter().any(|h| h.line_0 == 6 && h.label == ": f64"));
        assert!(hints.iter().any(|h| h.line_0 == 7 && h.label == ": &str"));
        // Explicit annotation must NOT get a duplicate type hint
        assert!(!hints.iter().any(|h| h.line_0 == 8 && h.kind == LspInlayHintKind::Type));
        // Parameter hints on `compute(10, 20)`
        let param_hints: Vec<&LspInlayHint> = hints
            .iter()
            .filter(|h| h.line_0 == 9 && h.kind == LspInlayHintKind::Parameter)
            .collect();
        assert_eq!(param_hints.len(), 2);
        assert_eq!(param_hints[0].label, "width:");
        assert_eq!(param_hints[1].label, "height:");
    }
}

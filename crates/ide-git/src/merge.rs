use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictResolution {
    Unresolved,
    AcceptOurs,
    AcceptTheirs,
    AcceptBoth,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictHunk {
    pub id: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub ours_label: String,
    pub theirs_label: String,
    pub base_lines: Vec<String>,
    pub ours_lines: Vec<String>,
    pub theirs_lines: Vec<String>,
    pub resolution: ConflictResolution,
}

#[derive(Debug, Clone)]
pub struct ThreeWayMergeState {
    pub relative_path: PathBuf,
    pub full_path: PathBuf,
    pub base_text: String,
    pub ours_text: String,
    pub theirs_text: String,
    pub working_text: String,
    pub hunks: Vec<ConflictHunk>,
}

impl ThreeWayMergeState {
    pub fn set_hunk_resolution(&mut self, hunk_id: usize, resolution: ConflictResolution) {
        if let Some(hunk) = self.hunks.iter_mut().find(|h| h.id == hunk_id) {
            hunk.resolution = resolution;
        }
    }

    pub fn accept_all(&mut self, resolution: ConflictResolution) {
        for hunk in &mut self.hunks {
            hunk.resolution = resolution;
        }
    }

    pub fn unresolved_count(&self) -> usize {
        self.hunks
            .iter()
            .filter(|h| h.resolution == ConflictResolution::Unresolved)
            .count()
    }

    pub fn build_merged_output(&self) -> String {
        if self.hunks.is_empty() {
            return self.working_text.clone();
        }

        let lines: Vec<&str> = self.working_text.lines().collect();
        let eol = if self.working_text.contains("\r\n")
            || (self.working_text.is_empty()
                && (self.ours_text.contains("\r\n") || self.theirs_text.contains("\r\n")))
        {
            "\r\n"
        } else {
            "\n"
        };
        let had_trailing_newline = if !self.working_text.is_empty() {
            self.working_text.ends_with('\n')
        } else {
            self.ours_text.ends_with('\n') || self.theirs_text.ends_with('\n')
        };

        let mut sorted_hunks: Vec<&ConflictHunk> = self.hunks.iter().collect();
        sorted_hunks.sort_by_key(|h| h.start_line);

        let mut out_lines: Vec<&str> = Vec::with_capacity(lines.len());
        let mut cursor = 0usize;

        for hunk in sorted_hunks {
            let start = hunk.start_line.min(lines.len());
            if cursor < start {
                out_lines.extend_from_slice(&lines[cursor..start]);
                cursor = start;
            }
            let end_excl = if lines.is_empty() {
                0
            } else {
                (hunk.end_line + 1).min(lines.len())
            };

            match hunk.resolution {
                ConflictResolution::Unresolved => {
                    if start < end_excl {
                        out_lines.extend_from_slice(&lines[start..end_excl]);
                    }
                }
                ConflictResolution::AcceptOurs => {
                    out_lines.extend(hunk.ours_lines.iter().map(String::as_str));
                }
                ConflictResolution::AcceptTheirs => {
                    out_lines.extend(hunk.theirs_lines.iter().map(String::as_str));
                }
                ConflictResolution::AcceptBoth => {
                    out_lines.extend(hunk.ours_lines.iter().map(String::as_str));
                    out_lines.extend(hunk.theirs_lines.iter().map(String::as_str));
                }
            }
            cursor = cursor.max(end_excl);
        }

        if cursor < lines.len() {
            out_lines.extend_from_slice(&lines[cursor..]);
        }

        if out_lines.is_empty() {
            return String::new();
        }
        let mut result = out_lines.join(eol);
        if had_trailing_newline {
            result.push_str(eol);
        }
        result
    }
}

fn parse_marker_prefix(line: &str, ch: char) -> Option<&str> {
    let bytes = line.as_bytes();
    let target = ch as u8;
    let mut count = 0usize;
    while count < bytes.len() && bytes[count] == target {
        count += 1;
    }
    if count < 7 {
        return None;
    }
    let rest = &line[count..];
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

/// Parses Git merge conflict markers in `working_text`, supporting both standard
/// 2-way (`<<<<<<< / ======= / >>>>>>>`) and diff3 (`<<<<<<< / ||||||| / ======= / >>>>>>>`)
/// styles with 0-based `start_line` and inclusive `end_line`.
pub fn parse_conflict_markers(working_text: &str) -> Vec<ConflictHunk> {
    enum ParseSection {
        Outside,
        Ours,
        Base,
        Theirs,
    }

    let mut section = ParseSection::Outside;
    let mut start_line = 0usize;
    let mut ours_label = String::new();
    let mut ours_lines: Vec<String> = Vec::new();
    let mut base_lines: Vec<String> = Vec::new();
    let mut theirs_lines: Vec<String> = Vec::new();
    let mut hunks: Vec<ConflictHunk> = Vec::new();

    for (line_idx, line) in working_text.lines().enumerate() {
        match section {
            ParseSection::Outside => {
                if let Some(label) = parse_marker_prefix(line, '<') {
                    section = ParseSection::Ours;
                    start_line = line_idx;
                    ours_label = label.to_string();
                    ours_lines.clear();
                    base_lines.clear();
                    theirs_lines.clear();
                }
            }
            ParseSection::Ours => {
                if let Some(label) = parse_marker_prefix(line, '<') {
                    start_line = line_idx;
                    ours_label = label.to_string();
                    ours_lines.clear();
                    base_lines.clear();
                    theirs_lines.clear();
                } else if parse_marker_prefix(line, '|').is_some() {
                    section = ParseSection::Base;
                } else if parse_marker_prefix(line, '=').is_some_and(|r| r.is_empty()) {
                    section = ParseSection::Theirs;
                } else {
                    ours_lines.push(line.to_string());
                }
            }
            ParseSection::Base => {
                if parse_marker_prefix(line, '=').is_some_and(|r| r.is_empty()) {
                    section = ParseSection::Theirs;
                } else {
                    base_lines.push(line.to_string());
                }
            }
            ParseSection::Theirs => {
                if let Some(label) = parse_marker_prefix(line, '>') {
                    hunks.push(ConflictHunk {
                        id: hunks.len(),
                        start_line,
                        end_line: line_idx,
                        ours_label: std::mem::take(&mut ours_label),
                        theirs_label: label.to_string(),
                        base_lines: std::mem::take(&mut base_lines),
                        ours_lines: std::mem::take(&mut ours_lines),
                        theirs_lines: std::mem::take(&mut theirs_lines),
                        resolution: ConflictResolution::Unresolved,
                    });
                    section = ParseSection::Outside;
                } else {
                    theirs_lines.push(line.to_string());
                }
            }
        }
    }

    hunks
}

use crate::text_input::TextInputField;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000 | 0x0000_0400;

static SANDBOX_DB_SEQ: AtomicU64 = AtomicU64::new(1);

// ============================================================================
// Core Types & Enums
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DbEngineKind {
    Sqlite,
    Postgres,
    Mysql,
    Redis,
}

#[allow(dead_code)]
impl DbEngineKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Sqlite => "SQLite",
            Self::Postgres => "PostgreSQL",
            Self::Mysql => "MySQL",
            Self::Redis => "Redis",
        }
    }

    pub fn short_badge(&self) -> &'static str {
        match self {
            Self::Sqlite => "SQLite",
            Self::Postgres => "PG",
            Self::Mysql => "MySQL",
            Self::Redis => "Redis",
        }
    }

    pub fn default_port(&self) -> u16 {
        match self {
            Self::Sqlite => 0,
            Self::Postgres => 5432,
            Self::Mysql => 3306,
            Self::Redis => 6379,
        }
    }

    pub fn default_query(&self) -> &'static str {
        match self {
            Self::Sqlite => {
                "SELECT name, type FROM sqlite_master WHERE type IN ('table','view') AND name NOT LIKE 'sqlite_%' ORDER BY type, name;"
            }
            Self::Postgres => {
                "SELECT table_name, table_type FROM information_schema.tables WHERE table_schema = 'public' ORDER BY table_name LIMIT 200;"
            }
            Self::Mysql => "SHOW FULL TABLES;",
            Self::Redis => "SCAN 0 COUNT 100",
        }
    }

    pub fn quote_ident(&self, ident: &str) -> String {
        match self {
            Self::Mysql => format!("`{}`", ident.replace('`', "``")),
            Self::Sqlite | Self::Postgres => format!("\"{}\"", ident.replace('"', "\"\"")),
            Self::Redis => ident.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DbDiscoverySource {
    WorkspaceFile,
    EnvFile,
    DockerCompose,
    Prisma,
    ConfigFile,
    #[default]
    Custom,
    Sandbox,
}

impl DbDiscoverySource {
    pub fn badge(&self) -> &'static str {
        match self {
            Self::WorkspaceFile => "File",
            Self::EnvFile => ".env",
            Self::DockerCompose => "Compose",
            Self::Prisma => "Prisma",
            Self::ConfigFile => "Config",
            Self::Custom => "Custom",
            Self::Sandbox => "Sandbox",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DbConnectionProfile {
    pub id: String,
    pub name: String,
    pub kind: DbEngineKind,
    pub target: String,
    pub source: DbDiscoverySource,
    pub source_detail: String,
    pub docker_container: Option<String>,
    pub is_custom: bool,
}

impl Default for DbConnectionProfile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            kind: DbEngineKind::Sqlite,
            target: String::new(),
            source: DbDiscoverySource::Custom,
            source_detail: String::new(),
            docker_container: None,
            is_custom: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbObjectKind {
    Table,
    View,
    RedisKey,
}

#[derive(Debug, Clone)]
pub struct DbTableEntry {
    pub name: String,
    pub kind: DbObjectKind,
    pub meta_hint: String, // e.g., "TABLE", "VIEW", "string | ttl=-1"
}

#[derive(Debug, Clone, Default)]
pub struct DbColumnInfo {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default_value: Option<String>,
    pub is_primary_key: bool,
    pub extra: String,
}

#[derive(Debug, Clone, Default)]
pub struct DbForeignKeyInfo {
    pub column: String,
    pub ref_table: String,
    pub ref_column: String,
}

#[derive(Debug, Clone, Default)]
pub struct DbIndexInfo {
    pub name: String,
    pub unique: bool,
    pub columns: String,
}

#[derive(Debug, Clone, Default)]
pub struct DbTableSchema {
    pub table_name: String,
    pub columns: Vec<DbColumnInfo>,
    pub foreign_keys: Vec<DbForeignKeyInfo>,
    pub indexes: Vec<DbIndexInfo>,
    pub ddl: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct DbQueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// Per-cell NULL mask matching `rows[r][c]` when available.
    pub null_cells: Vec<Vec<bool>>,
    pub duration_ms: u64,
    pub affected_rows: Option<usize>,
    pub status_message: String,
    pub error: Option<String>,
}

impl DbQueryResult {
    pub fn is_null(&self, row: usize, col: usize) -> bool {
        self.null_cells
            .get(row)
            .and_then(|r| r.get(col))
            .copied()
            .unwrap_or_else(|| {
                self.rows
                    .get(row)
                    .and_then(|r| r.get(col))
                    .is_some_and(|v| v == "NULL")
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DbRightViewTab {
    #[default]
    Data,
    Structure,
    SqlConsole,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbModalKind {
    Connection { edit_idx: Option<usize> },
    AddRow,
    NewTable,
    AddColumn,
    ConfirmDropTable(String),
    ConfirmTruncateTable(String),
    ConfirmDeleteRow(usize),
}

#[derive(Debug, Clone)]
pub struct DbNewTableColumnDraft {
    pub name: TextInputField,
    pub data_type: String,
    pub is_pk: bool,
    pub not_null: bool,
    pub default_val: TextInputField,
}

impl DbNewTableColumnDraft {
    pub fn new(name: &str, data_type: &str, is_pk: bool, not_null: bool) -> Self {
        Self {
            name: TextInputField::new(false, name),
            data_type: data_type.to_string(),
            is_pk,
            not_null,
            default_val: TextInputField::single_line(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DbModalState {
    pub kind: DbModalKind,
    pub active_field: usize,
    pub status_msg: String,
    pub status_is_error: bool,
    // Connection modal fields
    pub conn_kind: DbEngineKind,
    pub conn_name: TextInputField,
    pub conn_target: TextInputField,
    pub conn_docker: TextInputField,
    // AddRow modal fields (one TextInputField per column)
    pub row_columns: Vec<DbColumnInfo>,
    pub row_values: Vec<TextInputField>,
    pub row_nulls: Vec<bool>,
    // NewTable modal fields
    pub new_table_name: TextInputField,
    pub new_table_cols: Vec<DbNewTableColumnDraft>,
    // AddColumn modal fields
    pub add_col_name: TextInputField,
    pub add_col_type: TextInputField,
    pub add_col_nullable: bool,
    pub add_col_default: TextInputField,
}

impl DbModalState {
    pub fn new_connection(existing: Option<(usize, &DbConnectionProfile)>) -> Self {
        let (edit_idx, kind, name, target, docker) = match existing {
            Some((idx, p)) => (
                Some(idx),
                p.kind,
                p.name.as_str(),
                p.target.as_str(),
                p.docker_container.as_deref().unwrap_or(""),
            ),
            None => (
                None,
                DbEngineKind::Postgres,
                "Local Database",
                "postgresql://postgres:postgres@localhost:5432/postgres",
                "",
            ),
        };
        Self {
            kind: DbModalKind::Connection { edit_idx },
            active_field: 0,
            status_msg: String::new(),
            status_is_error: false,
            conn_kind: kind,
            conn_name: TextInputField::new(false, name),
            conn_target: TextInputField::new(false, target),
            conn_docker: TextInputField::new(false, docker),
            row_columns: Vec::new(),
            row_values: Vec::new(),
            row_nulls: Vec::new(),
            new_table_name: TextInputField::single_line(),
            new_table_cols: Vec::new(),
            add_col_name: TextInputField::single_line(),
            add_col_type: TextInputField::new(false, "TEXT"),
            add_col_nullable: true,
            add_col_default: TextInputField::single_line(),
        }
    }

    pub fn new_add_row(columns: &[DbColumnInfo]) -> Self {
        let mut values = Vec::with_capacity(columns.len());
        let mut nulls = Vec::with_capacity(columns.len());
        for col in columns {
            values.push(TextInputField::single_line());
            nulls.push(col.nullable && col.default_value.is_none() && !col.is_primary_key);
        }
        Self {
            kind: DbModalKind::AddRow,
            active_field: 0,
            status_msg: String::new(),
            status_is_error: false,
            conn_kind: DbEngineKind::Sqlite,
            conn_name: TextInputField::single_line(),
            conn_target: TextInputField::single_line(),
            conn_docker: TextInputField::single_line(),
            row_columns: columns.to_vec(),
            row_values: values,
            row_nulls: nulls,
            new_table_name: TextInputField::single_line(),
            new_table_cols: Vec::new(),
            add_col_name: TextInputField::single_line(),
            add_col_type: TextInputField::single_line(),
            add_col_nullable: true,
            add_col_default: TextInputField::single_line(),
        }
    }

    pub fn new_table() -> Self {
        Self {
            kind: DbModalKind::NewTable,
            active_field: 0,
            status_msg: String::new(),
            status_is_error: false,
            conn_kind: DbEngineKind::Sqlite,
            conn_name: TextInputField::single_line(),
            conn_target: TextInputField::single_line(),
            conn_docker: TextInputField::single_line(),
            row_columns: Vec::new(),
            row_values: Vec::new(),
            row_nulls: Vec::new(),
            new_table_name: TextInputField::new(false, "new_table"),
            new_table_cols: vec![
                DbNewTableColumnDraft::new("id", "INTEGER", true, true),
                DbNewTableColumnDraft::new("name", "TEXT", false, true),
                DbNewTableColumnDraft::new("created_at", "TEXT", false, false),
            ],
            add_col_name: TextInputField::single_line(),
            add_col_type: TextInputField::single_line(),
            add_col_nullable: true,
            add_col_default: TextInputField::single_line(),
        }
    }

    pub fn new_add_column() -> Self {
        Self {
            kind: DbModalKind::AddColumn,
            active_field: 0,
            status_msg: String::new(),
            status_is_error: false,
            conn_kind: DbEngineKind::Sqlite,
            conn_name: TextInputField::single_line(),
            conn_target: TextInputField::single_line(),
            conn_docker: TextInputField::single_line(),
            row_columns: Vec::new(),
            row_values: Vec::new(),
            row_nulls: Vec::new(),
            new_table_name: TextInputField::single_line(),
            new_table_cols: Vec::new(),
            add_col_name: TextInputField::single_line(),
            add_col_type: TextInputField::new(false, "TEXT"),
            add_col_nullable: true,
            add_col_default: TextInputField::single_line(),
        }
    }

    pub fn new_confirm(kind: DbModalKind) -> Self {
        Self {
            kind,
            active_field: 0,
            status_msg: String::new(),
            status_is_error: false,
            conn_kind: DbEngineKind::Sqlite,
            conn_name: TextInputField::single_line(),
            conn_target: TextInputField::single_line(),
            conn_docker: TextInputField::single_line(),
            row_columns: Vec::new(),
            row_values: Vec::new(),
            row_nulls: Vec::new(),
            new_table_name: TextInputField::single_line(),
            new_table_cols: Vec::new(),
            add_col_name: TextInputField::single_line(),
            add_col_type: TextInputField::single_line(),
            add_col_nullable: true,
            add_col_default: TextInputField::single_line(),
        }
    }

    pub fn field_count(&self) -> usize {
        match &self.kind {
            DbModalKind::Connection { .. } => 3,
            DbModalKind::AddRow => self.row_values.len().max(1),
            DbModalKind::NewTable => 1 + self.new_table_cols.len() * 2,
            DbModalKind::AddColumn => 3,
            DbModalKind::ConfirmDropTable(_)
            | DbModalKind::ConfirmTruncateTable(_)
            | DbModalKind::ConfirmDeleteRow(_) => 0,
        }
    }

    pub fn active_input(&self) -> Option<&TextInputField> {
        match &self.kind {
            DbModalKind::Connection { .. } => match self.active_field {
                0 => Some(&self.conn_name),
                1 => Some(&self.conn_target),
                2 => Some(&self.conn_docker),
                _ => Some(&self.conn_name),
            },
            DbModalKind::AddRow => self.row_values.get(self.active_field),
            DbModalKind::NewTable => {
                if self.active_field == 0 {
                    Some(&self.new_table_name)
                } else {
                    let idx = (self.active_field - 1) / 2;
                    let sub = (self.active_field - 1) % 2;
                    self.new_table_cols.get(idx).map(|c| {
                        if sub == 0 {
                            &c.name
                        } else {
                            &c.default_val
                        }
                    })
                }
            }
            DbModalKind::AddColumn => match self.active_field {
                0 => Some(&self.add_col_name),
                1 => Some(&self.add_col_type),
                2 => Some(&self.add_col_default),
                _ => Some(&self.add_col_name),
            },
            _ => None,
        }
    }

    pub fn active_input_mut(&mut self) -> Option<&mut TextInputField> {
        match &self.kind {
            DbModalKind::Connection { .. } => match self.active_field {
                0 => Some(&mut self.conn_name),
                1 => Some(&mut self.conn_target),
                2 => Some(&mut self.conn_docker),
                _ => Some(&mut self.conn_name),
            },
            DbModalKind::AddRow => self.row_values.get_mut(self.active_field),
            DbModalKind::NewTable => {
                if self.active_field == 0 {
                    Some(&mut self.new_table_name)
                } else {
                    let idx = (self.active_field - 1) / 2;
                    let sub = (self.active_field - 1) % 2;
                    self.new_table_cols.get_mut(idx).map(|c| {
                        if sub == 0 {
                            &mut c.name
                        } else {
                            &mut c.default_val
                        }
                    })
                }
            }
            DbModalKind::AddColumn => match self.active_field {
                0 => Some(&mut self.add_col_name),
                1 => Some(&mut self.add_col_type),
                2 => Some(&mut self.add_col_default),
                _ => Some(&mut self.add_col_name),
            },
            _ => None,
        }
    }

    pub fn cycle_field(&mut self, reverse: bool) {
        let count = self.field_count();
        if count == 0 {
            return;
        }
        self.active_field = if reverse {
            (self.active_field + count - 1) % count
        } else {
            (self.active_field + 1) % count
        };
        if let DbModalKind::AddRow = self.kind {
            if let Some(is_null) = self.row_nulls.get_mut(self.active_field) {
                *is_null = false;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct DbInlineCellEdit {
    pub table: String,
    pub row_idx: usize,
    pub col_idx: usize,
    pub is_null: bool,
    pub input: TextInputField,
}

pub enum DbAsyncEvent {
    TablesLoaded {
        profile_id: String,
        tables: Vec<DbTableEntry>,
        result: DbQueryResult,
    },
    TableInspectLoaded {
        profile_id: String,
        table: String,
        schema: DbTableSchema,
        result: DbQueryResult,
    },
    QueryExecuted {
        profile_id: String,
        result: DbQueryResult,
        refresh_table: Option<String>,
        refresh_schema: bool,
    },
    ConnectionTested {
        profile_id: String,
        ok: bool,
        message: String,
    },
}

pub struct DatabaseExplorerState {
    pub profiles: Vec<DbConnectionProfile>,
    pub custom_profiles: Vec<DbConnectionProfile>,
    pub active_profile_idx: usize,
    pub tables: Vec<DbTableEntry>,
    pub expanded_tables: HashSet<String>,
    pub table_schemas: HashMap<String, DbTableSchema>,
    pub active_table: Option<String>,
    pub right_tab: DbRightViewTab,
    pub sql_files: Vec<PathBuf>,

    // Inputs
    pub query_input: TextInputField,
    pub filter_input: TextInputField,
    pub table_search_input: TextInputField,

    // Keep public `query_text` synced for backwards compatibility / tests
    pub query_text: String,
    pub query_history: Vec<String>,

    // Grid & sorting / pagination / selection
    pub sort_column: Option<String>,
    pub sort_desc: bool,
    pub page_index: usize,
    pub page_size: usize,
    pub selected_row: Option<usize>,
    pub selected_col: Option<usize>,
    pub inline_cell_edit: Option<DbInlineCellEdit>,

    // Scroll & status
    pub tree_scroll: usize,
    pub result_scroll: usize,
    pub result_scroll_x: usize,
    pub structure_scroll: usize,
    pub is_running: bool,
    pub last_result: Option<DbQueryResult>,
    pub connection_status: Option<(bool, String)>,
    pub modal: Option<DbModalState>,

    sandbox_db_path: PathBuf,
    rx: Option<mpsc::Receiver<DbAsyncEvent>>,
    last_workspace_root: Option<PathBuf>,
}

impl Default for DatabaseExplorerState {
    fn default() -> Self {
        let seq = SANDBOX_DB_SEQ.fetch_add(1, Ordering::Relaxed);
        let sandbox_db_path = std::env::temp_dir().join(format!(
            "rust-ai-ide-db-sandbox-{}-{seq}.sqlite",
            std::process::id()
        ));
        let default_sql = DbEngineKind::Sqlite.default_query().to_string();
        Self {
            profiles: Vec::new(),
            custom_profiles: Vec::new(),
            active_profile_idx: 0,
            tables: Vec::new(),
            expanded_tables: HashSet::new(),
            table_schemas: HashMap::new(),
            active_table: None,
            right_tab: DbRightViewTab::Data,
            sql_files: Vec::new(),
            query_input: TextInputField::new(true, &default_sql),
            filter_input: TextInputField::single_line(),
            table_search_input: TextInputField::single_line(),
            query_text: default_sql,
            query_history: Vec::new(),
            sort_column: None,
            sort_desc: false,
            page_index: 0,
            page_size: 100,
            selected_row: None,
            selected_col: None,
            inline_cell_edit: None,
            tree_scroll: 0,
            result_scroll: 0,
            result_scroll_x: 0,
            structure_scroll: 0,
            is_running: false,
            last_result: None,
            connection_status: None,
            modal: None,
            sandbox_db_path,
            rx: None,
            last_workspace_root: None,
        }
    }
}

impl Drop for DatabaseExplorerState {
    fn drop(&mut self) {
        if self.sandbox_db_path.exists() {
            let _ = fs::remove_file(&self.sandbox_db_path);
        }
    }
}

impl DatabaseExplorerState {
    pub fn active_profile(&self) -> Option<&DbConnectionProfile> {
        self.profiles.get(self.active_profile_idx)
    }

    pub fn effective_target(&self, profile: &DbConnectionProfile) -> String {
        if profile.kind == DbEngineKind::Sqlite && profile.target == ":memory:" {
            self.sandbox_db_path.to_string_lossy().to_string()
        } else {
            profile.target.clone()
        }
    }

    pub fn set_query_text(&mut self, sql: &str) {
        self.query_text = sql.to_string();
        self.query_input.set_text(sql);
    }

    pub fn sync_query_text_from_input(&mut self) {
        self.query_text = self.query_input.as_str().to_string();
    }

    pub fn discover_workspace_databases(&mut self, workspace_root: &Path) {
        self.last_workspace_root = Some(workspace_root.to_path_buf());
        let prev_active_id = self.active_profile().map(|p| p.id.clone());

        let discovery = discover_project_databases(workspace_root);
        self.sql_files = discovery.sql_files;

        let mut merged: Vec<DbConnectionProfile> = Vec::new();
        let mut seen_keys: HashSet<(u8, String)> = HashSet::new();

        let push_unique = |list: &mut Vec<DbConnectionProfile>,
                           seen: &mut HashSet<(u8, String)>,
                           p: DbConnectionProfile| {
            let key = (engine_key(p.kind), normalize_target_key(p.kind, &p.target));
            if seen.insert(key) {
                list.push(p);
            }
        };

        for p in discovery.profiles {
            push_unique(&mut merged, &mut seen_keys, p);
        }
        for cp in &self.custom_profiles {
            let mut p = cp.clone();
            p.is_custom = true;
            push_unique(&mut merged, &mut seen_keys, p);
        }

        // Always keep an interactive SQLite sandbox so the explorer works out of the box
        push_unique(
            &mut merged,
            &mut seen_keys,
            DbConnectionProfile {
                id: "sqlite:sandbox".to_string(),
                name: "SQLite (Sandbox)".to_string(),
                kind: DbEngineKind::Sqlite,
                target: ":memory:".to_string(),
                source: DbDiscoverySource::Sandbox,
                source_detail: "Local workspace sandbox".to_string(),
                docker_container: None,
                is_custom: false,
            },
        );

        self.profiles = merged;
        if let Some(prev_id) = prev_active_id {
            if let Some(idx) = self.profiles.iter().position(|p| p.id == prev_id) {
                self.active_profile_idx = idx;
                return;
            }
        }
        self.active_profile_idx = 0;
        if let Some(p) = self.profiles.first() {
            let q = p.kind.default_query().to_string();
            self.set_query_text(&q);
        }
    }

    pub fn select_profile(&mut self, idx: usize, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) {
        if idx >= self.profiles.len() {
            return;
        }
        self.active_profile_idx = idx;
        self.tables.clear();
        self.expanded_tables.clear();
        self.table_schemas.clear();
        self.active_table = None;
        self.sort_column = None;
        self.sort_desc = false;
        self.page_index = 0;
        self.selected_row = None;
        self.selected_col = None;
        self.inline_cell_edit = None;
        self.last_result = None;
        self.connection_status = None;
        self.filter_input.clear();
        let q = self.profiles[idx].kind.default_query().to_string();
        self.set_query_text(&q);
        self.refresh_tables(wakeup);
    }

    pub fn ensure_sqlite_file_profile_and_open(
        &mut self,
        path: &Path,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        let target_norm = normalize_target_key(DbEngineKind::Sqlite, &path.to_string_lossy());
        if let Some(idx) = self
            .profiles
            .iter()
            .position(|p| p.kind == DbEngineKind::Sqlite && normalize_target_key(p.kind, &p.target) == target_norm)
        {
            self.select_profile(idx, wakeup);
            return;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("sqlite.db")
            .to_string();
        let detail = self
            .last_workspace_root
            .as_ref()
            .and_then(|root| path.strip_prefix(root).ok())
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| path.display().to_string());
        let profile = DbConnectionProfile {
            id: format!("sqlite:{}", path.display()),
            name,
            kind: DbEngineKind::Sqlite,
            target: path.to_string_lossy().to_string(),
            source: DbDiscoverySource::WorkspaceFile,
            source_detail: detail,
            docker_container: None,
            is_custom: false,
        };
        self.profiles.insert(0, profile);
        self.select_profile(0, wakeup);
    }

    pub fn save_connection_modal(
        &mut self,
        edit_idx: Option<usize>,
        kind: DbEngineKind,
        name: String,
        target: String,
        docker: String,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        let clean_name = if name.trim().is_empty() {
            format!("{} Connection", kind.label())
        } else {
            name.trim().to_string()
        };
        let clean_target = target.trim().to_string();
        if clean_target.is_empty() {
            if let Some(m) = self.modal.as_mut() {
                m.status_msg = "Connection target / URI cannot be empty.".to_string();
                m.status_is_error = true;
            }
            return;
        }
        let docker_container = if docker.trim().is_empty() {
            None
        } else {
            Some(docker.trim().to_string())
        };
        let id = format!("custom:{}:{clean_name}:{clean_target}", engine_key(kind));
        let profile = DbConnectionProfile {
            id: id.clone(),
            name: clean_name,
            kind,
            target: clean_target,
            source: DbDiscoverySource::Custom,
            source_detail: "User connection".to_string(),
            docker_container,
            is_custom: true,
        };
        if let Some(idx) = edit_idx {
            if let Some(old) = self.profiles.get(idx).cloned() {
                if let Some(cp) = self.custom_profiles.iter_mut().find(|c| c.id == old.id) {
                    *cp = profile.clone();
                } else {
                    self.custom_profiles.push(profile.clone());
                }
                self.profiles[idx] = profile;
                self.modal = None;
                self.select_profile(idx, wakeup);
                return;
            }
        }
        self.custom_profiles.push(profile.clone());
        self.profiles.insert(0, profile);
        self.modal = None;
        self.select_profile(0, wakeup);
    }

    pub fn delete_profile(&mut self, idx: usize) {
        if idx >= self.profiles.len() {
            return;
        }
        let removed = self.profiles.remove(idx);
        self.custom_profiles.retain(|c| c.id != removed.id);
        if self.active_profile_idx >= self.profiles.len() {
            self.active_profile_idx = self.profiles.len().saturating_sub(1);
        }
        self.tables.clear();
        self.active_table = None;
        self.last_result = None;
    }

    pub fn test_active_connection(&mut self, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) {
        let Some(mut profile) = self.active_profile().cloned() else {
            return;
        };
        profile.target = self.effective_target(&profile);
        self.is_running = true;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        thread::spawn(move || {
            let (ok, message) = test_connection_blocking(&profile);
            let _ = tx.send(DbAsyncEvent::ConnectionTested {
                profile_id: profile.id,
                ok,
                message,
            });
            if let Some(cb) = wakeup {
                cb();
            }
        });
    }

    pub fn execute_active_query(&mut self, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.sync_query_text_from_input();
        let query = self.query_text.trim().to_string();
        if query.is_empty() {
            return;
        }
        self.push_query_history(&query);
        self.execute_raw_sql(query, None, false, wakeup);
    }

    pub fn execute_raw_sql(
        &mut self,
        query: String,
        refresh_table: Option<String>,
        refresh_schema: bool,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        let Some(mut profile) = self.active_profile().cloned() else {
            return;
        };
        profile.target = self.effective_target(&profile);
        self.is_running = true;
        self.result_scroll = 0;
        self.selected_row = None;
        self.selected_col = None;
        self.inline_cell_edit = None;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        thread::spawn(move || {
            let res = execute_db_query_blocking(&profile, &query);
            let _ = tx.send(DbAsyncEvent::QueryExecuted {
                profile_id: profile.id,
                result: res,
                refresh_table,
                refresh_schema,
            });
            if let Some(cb) = wakeup {
                cb();
            }
        });
    }

    pub fn refresh_tables(&mut self, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) {
        let Some(mut profile) = self.active_profile().cloned() else {
            return;
        };
        profile.target = self.effective_target(&profile);
        self.is_running = true;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        thread::spawn(move || {
            let (tables, res) = fetch_tables_blocking(&profile);
            let _ = tx.send(DbAsyncEvent::TablesLoaded {
                profile_id: profile.id,
                tables,
                result: res,
            });
            if let Some(cb) = wakeup {
                cb();
            }
        });
    }

    pub fn inspect_table(
        &mut self,
        table: &str,
        reset_pagination: bool,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        let Some(mut profile) = self.active_profile().cloned() else {
            return;
        };
        profile.target = self.effective_target(&profile);
        if reset_pagination {
            self.page_index = 0;
            self.sort_column = None;
            self.sort_desc = false;
            self.filter_input.clear();
        }
        self.active_table = Some(table.to_string());
        self.selected_row = None;
        self.selected_col = None;
        self.inline_cell_edit = None;
        self.result_scroll = 0;
        self.result_scroll_x = 0;

        let filter = self.filter_input.as_str().trim().to_string();
        let sort_col = self.sort_column.clone();
        let sort_desc = self.sort_desc;
        let page_size = self.page_size;
        let offset = self.page_index * self.page_size;
        let table_owned = table.to_string();
        let preview_sql = build_table_browse_query(
            profile.kind,
            &table_owned,
            &filter,
            sort_col.as_deref(),
            sort_desc,
            page_size,
            offset,
            None,
        );
        self.set_query_text(&preview_sql);

        self.is_running = true;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        thread::spawn(move || {
            let schema = fetch_table_schema_blocking(&profile, &table_owned);
            let col_names: Vec<String> = schema.columns.iter().map(|c| c.name.clone()).collect();
            let sql = build_table_browse_query(
                profile.kind,
                &table_owned,
                &filter,
                sort_col.as_deref(),
                sort_desc,
                page_size,
                offset,
                Some(&col_names),
            );
            let res = if profile.kind == DbEngineKind::Redis {
                inspect_redis_key_blocking(&profile, &table_owned)
            } else {
                execute_db_query_blocking(&profile, &sql)
            };
            let _ = tx.send(DbAsyncEvent::TableInspectLoaded {
                profile_id: profile.id,
                table: table_owned,
                schema,
                result: res,
            });
            if let Some(cb) = wakeup {
                cb();
            }
        });
    }

    pub fn toggle_table_sort(&mut self, col_name: &str, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) {
        let Some(tbl) = self.active_table.clone() else {
            return;
        };
        if self.sort_column.as_deref() == Some(col_name) {
            if !self.sort_desc {
                self.sort_desc = true;
            } else {
                self.sort_column = None;
                self.sort_desc = false;
            }
        } else {
            self.sort_column = Some(col_name.to_string());
            self.sort_desc = false;
        }
        self.page_index = 0;
        self.inspect_table(&tbl, false, wakeup);
    }

    pub fn apply_table_filter(&mut self, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Some(tbl) = self.active_table.clone() {
            self.page_index = 0;
            self.inspect_table(&tbl, false, wakeup);
        }
    }

    pub fn change_page(&mut self, delta: isize, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) {
        let Some(tbl) = self.active_table.clone() else {
            return;
        };
        let next = if delta < 0 {
            self.page_index.saturating_sub((-delta) as usize)
        } else {
            self.page_index.saturating_add(delta as usize)
        };
        if next != self.page_index {
            self.page_index = next;
            self.inspect_table(&tbl, false, wakeup);
        }
    }

    pub fn begin_inline_cell_edit(&mut self, row_idx: usize, col_idx: usize) -> bool {
        let Some(tbl) = self.active_table.clone() else {
            return false;
        };
        let Some(res) = &self.last_result else {
            return false;
        };
        let Some(val) = res.rows.get(row_idx).and_then(|r| r.get(col_idx)) else {
            return false;
        };
        let is_null = res.is_null(row_idx, col_idx);
        let init = if is_null { "" } else { val.as_str() };
        self.selected_row = Some(row_idx);
        self.selected_col = Some(col_idx);
        self.inline_cell_edit = Some(DbInlineCellEdit {
            table: tbl,
            row_idx,
            col_idx,
            is_null,
            input: TextInputField::new(false, init),
        });
        true
    }

    pub fn commit_inline_cell_edit(&mut self, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) -> bool {
        let Some(edit) = self.inline_cell_edit.take() else {
            return false;
        };
        let Some(profile) = self.active_profile().cloned() else {
            return false;
        };
        if profile.kind == DbEngineKind::Redis {
            if let Some(res) = &self.last_result {
                let key_type = res
                    .rows
                    .get(edit.row_idx)
                    .and_then(|r| r.first())
                    .map(|s| s.as_str())
                    .unwrap_or("");
                if key_type == "string" {
                    let cmd = format!(
                        "SET {} {}",
                        quote_redis_arg(&edit.table),
                        quote_redis_arg(edit.input.as_str())
                    );
                    self.execute_raw_sql(cmd, Some(edit.table), false, wakeup);
                    return true;
                }
            }
            return false;
        }
        let Some(res) = &self.last_result else {
            return false;
        };
        let Some(old_row) = res.rows.get(edit.row_idx) else {
            return false;
        };
        let new_val = if edit.is_null || edit.input.as_str() == "NULL" {
            None
        } else {
            Some(edit.input.as_str())
        };
        let pk_cols = self
            .table_schemas
            .get(&edit.table)
            .map(|s| {
                s.columns
                    .iter()
                    .filter(|c| c.is_primary_key)
                    .map(|c| c.name.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let old_nulls = (0..res.columns.len())
            .map(|c| res.is_null(edit.row_idx, c))
            .collect::<Vec<_>>();
        let Some(sql) = build_update_cell_sql(
            profile.kind,
            &edit.table,
            &res.columns,
            old_row,
            &old_nulls,
            &pk_cols,
            edit.col_idx,
            new_val,
        ) else {
            return false;
        };
        self.set_query_text(&sql);
        self.execute_raw_sql(sql, Some(edit.table), false, wakeup);
        true
    }

    pub fn submit_add_row_modal(&mut self, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) {
        let Some(profile) = self.active_profile().cloned() else {
            return;
        };
        let Some(table) = self.active_table.clone() else {
            return;
        };
        let Some(modal) = self.modal.take() else {
            return;
        };
        let mut col_names = Vec::new();
        let mut vals: Vec<Option<String>> = Vec::new();
        for (i, col) in modal.row_columns.iter().enumerate() {
            let is_null = modal.row_nulls.get(i).copied().unwrap_or(false);
            let txt = modal
                .row_values
                .get(i)
                .map(|f| f.as_str().to_string())
                .unwrap_or_default();
            // Skip blank auto-increment PK so DB assigns ID automatically
            if col.is_primary_key && txt.trim().is_empty() {
                continue;
            }
            col_names.push(col.name.clone());
            if is_null || txt == "NULL" {
                vals.push(None);
            } else {
                vals.push(Some(txt));
            }
        }
        let sql = build_insert_row_sql(profile.kind, &table, &col_names, &vals);
        self.set_query_text(&sql);
        self.execute_raw_sql(sql, Some(table), false, wakeup);
    }

    pub fn delete_row_confirmed(
        &mut self,
        row_idx: usize,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        let Some(profile) = self.active_profile().cloned() else {
            return;
        };
        let Some(table) = self.active_table.clone() else {
            return;
        };
        self.modal = None;
        if profile.kind == DbEngineKind::Redis {
            let cmd = format!("DEL {}", quote_redis_arg(&table));
            self.execute_raw_sql(cmd, None, true, wakeup);
            return;
        }
        let Some(res) = &self.last_result else {
            return;
        };
        let Some(row) = res.rows.get(row_idx) else {
            return;
        };
        let pk_cols = self
            .table_schemas
            .get(&table)
            .map(|s| {
                s.columns
                    .iter()
                    .filter(|c| c.is_primary_key)
                    .map(|c| c.name.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let row_nulls = (0..res.columns.len())
            .map(|c| res.is_null(row_idx, c))
            .collect::<Vec<_>>();
        if let Some(sql) =
            build_delete_row_sql(profile.kind, &table, &res.columns, row, &row_nulls, &pk_cols)
        {
            self.set_query_text(&sql);
            self.execute_raw_sql(sql, Some(table), false, wakeup);
        }
    }

    pub fn submit_new_table_modal(&mut self, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) {
        let Some(profile) = self.active_profile().cloned() else {
            return;
        };
        let Some(modal) = self.modal.as_ref() else {
            return;
        };
        let table_name = modal.new_table_name.as_str().trim().to_string();
        if table_name.is_empty() {
            if let Some(m) = self.modal.as_mut() {
                m.status_msg = "Table name cannot be empty.".to_string();
                m.status_is_error = true;
            }
            return;
        }
        let cols: Vec<(String, String, bool, bool, String)> = modal
            .new_table_cols
            .iter()
            .filter(|c| !c.name.as_str().trim().is_empty())
            .map(|c| {
                (
                    c.name.as_str().trim().to_string(),
                    c.data_type.clone(),
                    c.is_pk,
                    c.not_null,
                    c.default_val.as_str().trim().to_string(),
                )
            })
            .collect();
        if cols.is_empty() {
            if let Some(m) = self.modal.as_mut() {
                m.status_msg = "Add at least one column.".to_string();
                m.status_is_error = true;
            }
            return;
        }
        let sql = build_create_table_sql(profile.kind, &table_name, &cols);
        self.modal = None;
        self.active_table = Some(table_name.clone());
        self.set_query_text(&sql);
        self.execute_raw_sql(sql, Some(table_name), true, wakeup);
    }

    pub fn submit_add_column_modal(&mut self, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) {
        let Some(profile) = self.active_profile().cloned() else {
            return;
        };
        let Some(table) = self.active_table.clone() else {
            return;
        };
        let Some(modal) = self.modal.as_ref() else {
            return;
        };
        let col_name = modal.add_col_name.as_str().trim().to_string();
        let col_type = modal.add_col_type.as_str().trim().to_string();
        if col_name.is_empty() || col_type.is_empty() {
            if let Some(m) = self.modal.as_mut() {
                m.status_msg = "Column name and type are required.".to_string();
                m.status_is_error = true;
            }
            return;
        }
        let nullable = modal.add_col_nullable;
        let def_val = modal.add_col_default.as_str().trim().to_string();
        let sql = build_add_column_sql(
            profile.kind,
            &table,
            &col_name,
            &col_type,
            nullable,
            &def_val,
        );
        self.modal = None;
        self.set_query_text(&sql);
        self.execute_raw_sql(sql, Some(table), true, wakeup);
    }

    pub fn drop_column(
        &mut self,
        table: &str,
        column: &str,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        let Some(profile) = self.active_profile().cloned() else {
            return;
        };
        let sql = format!(
            "ALTER TABLE {} DROP COLUMN {};",
            profile.kind.quote_ident(table),
            profile.kind.quote_ident(column)
        );
        self.set_query_text(&sql);
        self.execute_raw_sql(sql, Some(table.to_string()), true, wakeup);
    }

    pub fn drop_table_confirmed(
        &mut self,
        table: &str,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        let Some(profile) = self.active_profile().cloned() else {
            return;
        };
        self.modal = None;
        let sql = if profile.kind == DbEngineKind::Redis {
            format!("DEL {}", quote_redis_arg(table))
        } else {
            format!("DROP TABLE {};", profile.kind.quote_ident(table))
        };
        if self.active_table.as_deref() == Some(table) {
            self.active_table = None;
        }
        self.table_schemas.remove(table);
        self.set_query_text(&sql);
        self.execute_raw_sql(sql, None, true, wakeup);
    }

    pub fn truncate_table_confirmed(
        &mut self,
        table: &str,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        let Some(profile) = self.active_profile().cloned() else {
            return;
        };
        self.modal = None;
        let sql = match profile.kind {
            DbEngineKind::Sqlite => format!("DELETE FROM {};", profile.kind.quote_ident(table)),
            DbEngineKind::Postgres | DbEngineKind::Mysql => {
                format!("TRUNCATE TABLE {};", profile.kind.quote_ident(table))
            }
            DbEngineKind::Redis => format!("DEL {}", quote_redis_arg(table)),
        };
        self.set_query_text(&sql);
        self.execute_raw_sql(sql, Some(table.to_string()), false, wakeup);
    }

    pub fn filtered_tables(&self) -> Vec<&DbTableEntry> {
        let q = self.table_search_input.as_str().trim().to_ascii_lowercase();
        self.tables
            .iter()
            .filter(|t| q.is_empty() || t.name.to_ascii_lowercase().contains(&q))
            .collect()
    }

    pub fn poll_updates(&mut self, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) -> bool {
        let Some(rx) = &self.rx else {
            return false;
        };
        let Ok(ev) = rx.try_recv() else {
            return false;
        };
        self.is_running = false;
        self.rx = None;
        let active_id = self.active_profile().map(|p| p.id.clone());

        match ev {
            DbAsyncEvent::TablesLoaded {
                profile_id,
                tables,
                result,
            } => {
                if active_id.as_deref() == Some(profile_id.as_str()) {
                    if result.error.is_none() {
                        let first_table = tables.first().map(|t| t.name.clone());
                        self.tables = tables;
                        self.connection_status = Some((
                            true,
                            format!("{} table(s) ({}ms)", self.tables.len(), result.duration_ms),
                        ));
                        // If no table selected yet and we found tables, inspect first automatically
                        if self.active_table.is_none() {
                            if let Some(tbl) = first_table {
                                self.inspect_table(&tbl, true, wakeup);
                                return true;
                            }
                        }
                    } else if let Some(err) = &result.error {
                        self.connection_status = Some((false, err.clone()));
                    }
                    self.last_result = Some(result);
                }
            }
            DbAsyncEvent::TableInspectLoaded {
                profile_id,
                table,
                schema,
                result,
            } => {
                if active_id.as_deref() == Some(profile_id.as_str()) {
                    self.table_schemas.insert(table, schema);
                    self.connection_status = Some((
                        result.error.is_none(),
                        result
                            .error
                            .clone()
                            .unwrap_or_else(|| result.status_message.clone()),
                    ));
                    self.last_result = Some(result);
                }
            }
            DbAsyncEvent::QueryExecuted {
                profile_id,
                result,
                refresh_table,
                refresh_schema,
            } => {
                if active_id.as_deref() == Some(profile_id.as_str()) {
                    let ok = result.error.is_none();
                    self.last_result = Some(result);
                    if ok {
                        if refresh_schema {
                            if let Some(tbl) = refresh_table {
                                self.active_table = Some(tbl);
                            }
                            self.refresh_tables(wakeup);
                            return true;
                        } else if let Some(tbl) = refresh_table {
                            self.inspect_table(&tbl, false, wakeup);
                            return true;
                        }
                    }
                }
            }
            DbAsyncEvent::ConnectionTested {
                profile_id,
                ok,
                message,
            } => {
                if active_id.as_deref() == Some(profile_id.as_str()) {
                    self.connection_status = Some((ok, message.clone()));
                    if let Some(m) = self.modal.as_mut() {
                        m.status_msg = message;
                        m.status_is_error = !ok;
                    }
                }
            }
        }
        true
    }

    fn push_query_history(&mut self, sql: &str) {
        if self.query_history.first().map(|s| s.as_str()) != Some(sql) {
            self.query_history.insert(0, sql.to_string());
            self.query_history.truncate(20);
        }
    }
}

// ============================================================================
// Project Database Discovery (SQLite, .env, docker-compose, Prisma, Spring, etc.)
// ============================================================================

#[derive(Debug, Default)]
pub struct ProjectDbDiscovery {
    pub profiles: Vec<DbConnectionProfile>,
    pub sql_files: Vec<PathBuf>,
}

pub fn is_sqlite_file_path(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(ext.as_str(), "db" | "sqlite" | "sqlite3" | "db3" | "s3db") {
        return true;
    }
    false
}

pub fn discover_project_databases(workspace_root: &Path) -> ProjectDbDiscovery {
    let mut out = ProjectDbDiscovery::default();
    if !workspace_root.exists() {
        return out;
    }

    let mut env_vars: HashMap<String, String> = HashMap::new();
    let mut env_files: Vec<PathBuf> = Vec::new();
    let mut compose_files: Vec<PathBuf> = Vec::new();
    let mut prisma_files: Vec<PathBuf> = Vec::new();
    let mut config_files: Vec<PathBuf> = Vec::new();

    let mut stack: Vec<(PathBuf, usize)> = vec![(workspace_root.to_path_buf(), 0)];
    let mut visited_files = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if depth > 5 || visited_files > 4000 {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            let fname = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let lower = fname.to_ascii_lowercase();
            if p.is_dir() {
                if matches!(
                    lower.as_str(),
                    ".git"
                        | "node_modules"
                        | "target"
                        | "dist"
                        | "build"
                        | ".next"
                        | ".nuxt"
                        | ".output"
                        | ".vite"
                        | ".venv"
                        | "venv"
                        | "__pycache__"
                        | ".pnpm-store"
                        | ".idea"
                        | ".vscode"
                        | "vendor"
                ) {
                    continue;
                }
                stack.push((p, depth + 1));
                continue;
            }
            visited_files += 1;
            if visited_files > 4000 {
                break;
            }
            let rel = rel_display(workspace_root, &p);

            // 1. SQLite files
            if is_sqlite_file_path(&p) {
                out.profiles.push(DbConnectionProfile {
                    id: format!("sqlite:{}", p.display()),
                    name: fname.to_string(),
                    kind: DbEngineKind::Sqlite,
                    target: p.to_string_lossy().to_string(),
                    source: DbDiscoverySource::WorkspaceFile,
                    source_detail: rel,
                    docker_container: None,
                    is_custom: false,
                });
                continue;
            }

            // 2. .sql files
            if lower.ends_with(".sql") {
                out.sql_files.push(p);
                continue;
            }

            // 3. .env* files
            if lower == ".env" || lower.starts_with(".env.") {
                env_files.push(p);
                continue;
            }

            // 4. docker-compose / compose
            if matches!(
                lower.as_str(),
                "docker-compose.yml"
                    | "docker-compose.yaml"
                    | "compose.yml"
                    | "compose.yaml"
            ) {
                compose_files.push(p);
                continue;
            }

            // 5. Prisma schema
            if lower == "schema.prisma" {
                prisma_files.push(p);
                continue;
            }

            // 6. Framework config files
            if matches!(
                lower.as_str(),
                "application.yml"
                    | "application.yaml"
                    | "application.properties"
                    | "alembic.ini"
                    | "database.yml"
                    | "appsettings.json"
                    | "appsettings.development.json"
                    | "drizzle.config.ts"
                    | "drizzle.config.js"
                    | "knexfile.js"
                    | "knexfile.ts"
            ) {
                config_files.push(p);
            }
        }
    }

    out.sql_files.sort();

    // Parse .env files (prioritize `.env` and `.env.local` before `.env.example`)
    env_files.sort_by_key(|p| {
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if name == ".env" {
            0
        } else if name == ".env.local" {
            1
        } else if name.contains("example") || name.contains("sample") {
            3
        } else {
            2
        }
    });
    for ef in &env_files {
        parse_env_file_databases(workspace_root, ef, &mut env_vars, &mut out.profiles);
    }

    for cf in &compose_files {
        parse_docker_compose_databases(workspace_root, cf, &mut out.profiles);
    }

    for pf in &prisma_files {
        parse_prisma_databases(workspace_root, pf, &env_vars, &mut out.profiles);
    }

    for cfg in &config_files {
        parse_framework_config_databases(workspace_root, cfg, &mut out.profiles);
    }

    out
}

fn rel_display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.display().to_string())
}

fn strip_quotes(s: &str) -> String {
    let t = s.trim();
    if (t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
        || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2)
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn resolve_env_interpolation(val: &str, vars: &HashMap<String, String>) -> String {
    let mut out = val.to_string();
    for _ in 0..4 {
        let mut changed = false;
        let mut next = String::with_capacity(out.len());
        let bytes = out.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if i + 1 < bytes.len() && bytes[i] == b'$' && bytes[i + 1] == b'{' {
                if let Some(end) = out[i + 2..].find('}') {
                    let key = &out[i + 2..i + 2 + end];
                    if let Some(repl) = vars.get(key) {
                        next.push_str(repl);
                        i += 3 + end;
                        changed = true;
                        continue;
                    }
                }
            }
            let ch = out[i..].chars().next().unwrap();
            next.push(ch);
            i += ch.len_utf8();
        }
        out = next;
        if !changed {
            break;
        }
    }
    out
}

fn parse_env_file_databases(
    workspace_root: &Path,
    env_path: &Path,
    all_vars: &mut HashMap<String, String>,
    out: &mut Vec<DbConnectionProfile>,
) {
    let Ok(raw) = fs::read_to_string(env_path) else {
        return;
    };
    let rel = rel_display(workspace_root, env_path);
    let file_label = env_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(".env");
    let mut local_vars: HashMap<String, String> = HashMap::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cleaned = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        let Some((k, v)) = cleaned.split_once('=') else {
            continue;
        };
        let key = k.trim().to_string();
        let mut val = strip_quotes(v);
        if let Some(idx) = val.find(" #") {
            if !v.trim().starts_with('"') && !v.trim().starts_with('\'') {
                val = val[..idx].trim().to_string();
            }
        }
        local_vars.insert(key.clone(), val.clone());
        all_vars.entry(key).or_insert(val);
    }

    // Check URL-style keys
    for (k, raw_v) in &local_vars {
        let v = resolve_env_interpolation(raw_v, &local_vars);
        let uk = k.to_ascii_uppercase();
        let looks_like_db_key = uk.contains("DATABASE")
            || uk.contains("DB_URL")
            || uk.contains("DB_URI")
            || uk.contains("POSTGRES")
            || uk.contains("MYSQL")
            || uk.contains("REDIS")
            || uk.contains("SQLITE")
            || uk.contains("DIRECT_URL");
        if !looks_like_db_key {
            continue;
        }
        if let Some((kind, target)) = classify_connection_uri(workspace_root, env_path.parent(), &v)
        {
            let name = format!("{} ({})", derive_profile_display_name(kind, &target, k), file_label);
            out.push(DbConnectionProfile {
                id: format!("env:{}:{k}:{}", rel, target),
                name,
                kind,
                target,
                source: DbDiscoverySource::EnvFile,
                source_detail: format!("{rel}: {k}"),
                docker_container: None,
                is_custom: false,
            });
        }
    }

    // Check composite Laravel/Nest/Django/Spring style vars: DB_CONNECTION/DB_DRIVER + DB_HOST + DB_DATABASE
    let driver = local_vars
        .get("DB_CONNECTION")
        .or_else(|| local_vars.get("DB_DRIVER"))
        .or_else(|| local_vars.get("DATABASE_ENGINE"))
        .map(|s| s.to_ascii_lowercase());
    if let Some(drv) = driver {
        let host = local_vars
            .get("DB_HOST")
            .cloned()
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let port = local_vars.get("DB_PORT").cloned();
        let db = local_vars
            .get("DB_DATABASE")
            .or_else(|| local_vars.get("DB_NAME"))
            .cloned()
            .unwrap_or_default();
        let user = local_vars
            .get("DB_USERNAME")
            .or_else(|| local_vars.get("DB_USER"))
            .cloned()
            .unwrap_or_default();
        let pass = local_vars
            .get("DB_PASSWORD")
            .or_else(|| local_vars.get("DB_PASS"))
            .cloned()
            .unwrap_or_default();

        if drv.contains("sqlite") && !db.is_empty() {
            let resolved = resolve_sqlite_path(workspace_root, env_path.parent(), &db);
            out.push(DbConnectionProfile {
                id: format!("env-composite:{rel}:sqlite:{resolved}"),
                name: format!("SQLite ({file_label})"),
                kind: DbEngineKind::Sqlite,
                target: resolved,
                source: DbDiscoverySource::EnvFile,
                source_detail: format!("{rel}: DB_CONNECTION=sqlite"),
                docker_container: None,
                is_custom: false,
            });
        } else if drv.contains("postgres") || drv == "pgsql" || drv == "pg" {
            let p = port.unwrap_or_else(|| "5432".to_string());
            let uri = format_uri("postgresql", &user, &pass, &host, &p, &db);
            out.push(DbConnectionProfile {
                id: format!("env-composite:{rel}:pg:{uri}"),
                name: format!("PG {} ({file_label})", if db.is_empty() { &host } else { &db }),
                kind: DbEngineKind::Postgres,
                target: uri,
                source: DbDiscoverySource::EnvFile,
                source_detail: format!("{rel}: DB_HOST={host}"),
                docker_container: None,
                is_custom: false,
            });
        } else if drv.contains("mysql") || drv.contains("mariadb") {
            let p = port.unwrap_or_else(|| "3306".to_string());
            let uri = format_uri("mysql", &user, &pass, &host, &p, &db);
            out.push(DbConnectionProfile {
                id: format!("env-composite:{rel}:mysql:{uri}"),
                name: format!("MySQL {} ({file_label})", if db.is_empty() { &host } else { &db }),
                kind: DbEngineKind::Mysql,
                target: uri,
                source: DbDiscoverySource::EnvFile,
                source_detail: format!("{rel}: DB_HOST={host}"),
                docker_container: None,
                is_custom: false,
            });
        }
    }

    // Composite Redis vars: REDIS_HOST
    if let Some(rhost) = local_vars.get("REDIS_HOST") {
        if !rhost.is_empty() {
            let rport = local_vars
                .get("REDIS_PORT")
                .cloned()
                .unwrap_or_else(|| "6379".to_string());
            let rpass = local_vars.get("REDIS_PASSWORD").cloned().unwrap_or_default();
            let uri = if rpass.is_empty() {
                format!("redis://{rhost}:{rport}")
            } else {
                format!("redis://:{rpass}@{rhost}:{rport}")
            };
            out.push(DbConnectionProfile {
                id: format!("env-composite:{rel}:redis:{uri}"),
                name: format!("Redis {rhost}:{rport} ({file_label})"),
                kind: DbEngineKind::Redis,
                target: uri,
                source: DbDiscoverySource::EnvFile,
                source_detail: format!("{rel}: REDIS_HOST"),
                docker_container: None,
                is_custom: false,
            });
        }
    }
}

#[derive(Default)]
struct ComposeServiceDraft {
    name: String,
    image: String,
    container_name: Option<String>,
    host_port: Option<String>,
    env: HashMap<String, String>,
}

fn parse_docker_compose_databases(
    workspace_root: &Path,
    compose_path: &Path,
    out: &mut Vec<DbConnectionProfile>,
) {
    let Ok(raw) = fs::read_to_string(compose_path) else {
        return;
    };
    let rel = rel_display(workspace_root, compose_path);
    let mut services: Vec<ComposeServiceDraft> = Vec::new();
    let mut in_services = false;
    let mut services_indent = 0usize;
    let mut current_svc: Option<ComposeServiceDraft> = None;
    let mut svc_indent = 0usize;
    let mut section = "";

    for raw_line in raw.lines() {
        let no_comment = raw_line.split('#').next().unwrap_or("");
        if no_comment.trim().is_empty() {
            continue;
        }
        let indent = no_comment.len() - no_comment.trim_start().len();
        let trimmed = no_comment.trim();

        if trimmed == "services:" {
            in_services = true;
            services_indent = indent;
            continue;
        }
        if !in_services {
            continue;
        }
        if indent <= services_indent && trimmed.ends_with(':') {
            if let Some(svc) = current_svc.take() {
                services.push(svc);
            }
            in_services = false;
            continue;
        }
        // Service header: e.g. `  postgres:`
        if (current_svc.is_none() || indent <= svc_indent) && trimmed.ends_with(':') && !trimmed.starts_with('-') {
            if let Some(svc) = current_svc.take() {
                services.push(svc);
            }
            svc_indent = indent;
            section = "";
            current_svc = Some(ComposeServiceDraft {
                name: trimmed.trim_end_matches(':').trim().to_string(),
                ..Default::default()
            });
            continue;
        }

        let Some(svc) = current_svc.as_mut() else {
            continue;
        };

        if let Some(rest) = trimmed.strip_prefix("image:") {
            svc.image = strip_quotes(rest);
            section = "";
        } else if let Some(rest) = trimmed.strip_prefix("container_name:") {
            svc.container_name = Some(strip_quotes(rest));
            section = "";
        } else if trimmed == "ports:" {
            section = "ports";
        } else if trimmed == "environment:" {
            section = "environment";
        } else if trimmed.ends_with(':') && !trimmed.starts_with('-') && indent <= svc_indent + 2 {
            section = "";
        } else if section == "ports" && trimmed.starts_with('-') {
            let port_expr = strip_quotes(trimmed.trim_start_matches('-').trim());
            // e.g. "5433:5432" or "127.0.0.1:5433:5432"
            let clean = port_expr.split('/').next().unwrap_or(&port_expr);
            let parts: Vec<&str> = clean.split(':').collect();
            if parts.len() >= 2 {
                let host_p = parts[parts.len() - 2].trim();
                if host_p.chars().all(|c| c.is_ascii_digit()) && !host_p.is_empty() {
                    svc.host_port = Some(host_p.to_string());
                }
            }
        } else if section == "environment" {
            let kv_raw = trimmed.trim_start_matches('-').trim();
            if let Some((k, v)) = kv_raw.split_once('=').or_else(|| kv_raw.split_once(':')) {
                svc.env.insert(k.trim().to_string(), strip_quotes(v));
            }
        }
    }
    if let Some(svc) = current_svc {
        services.push(svc);
    }

    for svc in services {
        let img = svc.image.to_ascii_lowercase();
        let cname = svc.container_name.clone().or_else(|| Some(svc.name.clone()));
        if img.contains("postgres") || img.contains("postgis") || img.contains("timescale") {
            let port = svc.host_port.unwrap_or_else(|| "5432".to_string());
            let user = svc
                .env
                .get("POSTGRES_USER")
                .cloned()
                .unwrap_or_else(|| "postgres".to_string());
            let pass = svc
                .env
                .get("POSTGRES_PASSWORD")
                .cloned()
                .unwrap_or_default();
            let db = svc
                .env
                .get("POSTGRES_DB")
                .cloned()
                .unwrap_or_else(|| user.clone());
            let uri = format_uri("postgresql", &user, &pass, "localhost", &port, &db);
            out.push(DbConnectionProfile {
                id: format!("compose:{rel}:{}:{}", svc.name, uri),
                name: format!("PG {} (:{port})", svc.name),
                kind: DbEngineKind::Postgres,
                target: uri,
                source: DbDiscoverySource::DockerCompose,
                source_detail: format!("{rel} · {}", svc.name),
                docker_container: cname,
                is_custom: false,
            });
        } else if img.contains("mysql") || img.contains("mariadb") {
            let port = svc.host_port.unwrap_or_else(|| "3306".to_string());
            let user = svc
                .env
                .get("MYSQL_USER")
                .or_else(|| svc.env.get("MARIADB_USER"))
                .cloned()
                .unwrap_or_else(|| "root".to_string());
            let pass = svc
                .env
                .get("MYSQL_PASSWORD")
                .or_else(|| svc.env.get("MYSQL_ROOT_PASSWORD"))
                .or_else(|| svc.env.get("MARIADB_PASSWORD"))
                .or_else(|| svc.env.get("MARIADB_ROOT_PASSWORD"))
                .cloned()
                .unwrap_or_default();
            let db = svc
                .env
                .get("MYSQL_DATABASE")
                .or_else(|| svc.env.get("MARIADB_DATABASE"))
                .cloned()
                .unwrap_or_default();
            let uri = format_uri("mysql", &user, &pass, "localhost", &port, &db);
            out.push(DbConnectionProfile {
                id: format!("compose:{rel}:{}:{}", svc.name, uri),
                name: format!("MySQL {} (:{port})", svc.name),
                kind: DbEngineKind::Mysql,
                target: uri,
                source: DbDiscoverySource::DockerCompose,
                source_detail: format!("{rel} · {}", svc.name),
                docker_container: cname,
                is_custom: false,
            });
        } else if img.contains("redis") || img.contains("valkey") {
            let port = svc.host_port.unwrap_or_else(|| "6379".to_string());
            let pass = svc.env.get("REDIS_PASSWORD").cloned().unwrap_or_default();
            let uri = if pass.is_empty() {
                format!("redis://localhost:{port}")
            } else {
                format!("redis://:{pass}@localhost:{port}")
            };
            out.push(DbConnectionProfile {
                id: format!("compose:{rel}:{}:{}", svc.name, uri),
                name: format!("Redis {} (:{port})", svc.name),
                kind: DbEngineKind::Redis,
                target: uri,
                source: DbDiscoverySource::DockerCompose,
                source_detail: format!("{rel} · {}", svc.name),
                docker_container: cname,
                is_custom: false,
            });
        }
    }
}

fn parse_prisma_databases(
    workspace_root: &Path,
    prisma_path: &Path,
    env_vars: &HashMap<String, String>,
    out: &mut Vec<DbConnectionProfile>,
) {
    let Ok(raw) = fs::read_to_string(prisma_path) else {
        return;
    };
    let rel = rel_display(workspace_root, prisma_path);
    let mut in_ds = false;
    let mut provider = String::new();
    let mut url_expr = String::new();

    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with("datasource ") && t.contains('{') {
            in_ds = true;
            provider.clear();
            url_expr.clear();
            continue;
        }
        if in_ds {
            if t.starts_with('}') {
                break;
            }
            if let Some(rest) = t.strip_prefix("provider") {
                if let Some((_, val)) = rest.split_once('=') {
                    provider = strip_quotes(val).to_ascii_lowercase();
                }
            } else if let Some(rest) = t.strip_prefix("url") {
                if let Some((_, val)) = rest.split_once('=') {
                    url_expr = val.trim().to_string();
                }
            }
        }
    }

    if url_expr.is_empty() {
        return;
    }
    let resolved_url = if let Some(inner) = url_expr
        .strip_prefix("env(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let key = strip_quotes(inner);
        env_vars.get(&key).cloned().unwrap_or_default()
    } else {
        strip_quotes(&url_expr)
    };
    if resolved_url.is_empty() {
        return;
    }

    if let Some((kind, target)) =
        classify_connection_uri(workspace_root, prisma_path.parent(), &resolved_url)
    {
        out.push(DbConnectionProfile {
            id: format!("prisma:{rel}:{target}"),
            name: format!("Prisma {}", kind.label()),
            kind,
            target,
            source: DbDiscoverySource::Prisma,
            source_detail: format!("{rel} ({provider})"),
            docker_container: None,
            is_custom: false,
        });
    }
}

fn parse_framework_config_databases(
    workspace_root: &Path,
    cfg_path: &Path,
    out: &mut Vec<DbConnectionProfile>,
) {
    let Ok(raw) = fs::read_to_string(cfg_path) else {
        return;
    };
    let rel = rel_display(workspace_root, cfg_path);
    let fname = cfg_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
            continue;
        }
        // Scan for jdbc:postgresql://, jdbc:mysql://, jdbc:sqlite:, postgresql://, mysql://, redis://, sqlite:///
        for token in trimmed.split(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',' || c == ';') {
            if token.starts_with("jdbc:")
                || token.starts_with("postgresql://")
                || token.starts_with("postgres://")
                || token.starts_with("mysql://")
                || token.starts_with("mariadb://")
                || token.starts_with("redis://")
                || token.starts_with("sqlite:")
            {
                let clean = token.strip_prefix("jdbc:").unwrap_or(token);
                if let Some((kind, target)) =
                    classify_connection_uri(workspace_root, cfg_path.parent(), clean)
                {
                    out.push(DbConnectionProfile {
                        id: format!("cfg:{rel}:{target}"),
                        name: format!("{} ({fname})", kind.label()),
                        kind,
                        target,
                        source: DbDiscoverySource::ConfigFile,
                        source_detail: rel.clone(),
                        docker_container: None,
                        is_custom: false,
                    });
                }
            }
        }
    }
}

fn classify_connection_uri(
    workspace_root: &Path,
    base_dir: Option<&Path>,
    raw: &str,
) -> Option<(DbEngineKind, String)> {
    let val = raw.trim();
    if val.is_empty() {
        return None;
    }
    let lower = val.to_ascii_lowercase();
    if lower.starts_with("postgres://") || lower.starts_with("postgresql://") {
        return Some((DbEngineKind::Postgres, val.to_string()));
    }
    if lower.starts_with("mysql://") || lower.starts_with("mariadb://") {
        return Some((DbEngineKind::Mysql, val.to_string()));
    }
    if lower.starts_with("redis://") || lower.starts_with("rediss://") {
        return Some((DbEngineKind::Redis, val.to_string()));
    }
    if let Some(rest) = val
        .strip_prefix("sqlite:///")
        .or_else(|| val.strip_prefix("sqlite://"))
        .or_else(|| val.strip_prefix("sqlite:"))
        .or_else(|| val.strip_prefix("file:"))
    {
        if rest == ":memory:" {
            return None;
        }
        let path_part = rest.split('?').next().unwrap_or(rest);
        let resolved = resolve_sqlite_path(workspace_root, base_dir, path_part);
        return Some((DbEngineKind::Sqlite, resolved));
    }
    if lower.ends_with(".db") || lower.ends_with(".sqlite") || lower.ends_with(".sqlite3") {
        let resolved = resolve_sqlite_path(workspace_root, base_dir, val);
        return Some((DbEngineKind::Sqlite, resolved));
    }
    None
}

fn resolve_sqlite_path(workspace_root: &Path, base_dir: Option<&Path>, raw_path: &str) -> String {
    let p = Path::new(raw_path);
    if p.is_absolute() {
        return p.to_string_lossy().to_string();
    }
    let anchor = base_dir.unwrap_or(workspace_root);
    let candidate = anchor.join(p);
    if candidate.exists() {
        return candidate.to_string_lossy().to_string();
    }
    workspace_root.join(p).to_string_lossy().to_string()
}

fn format_uri(scheme: &str, user: &str, pass: &str, host: &str, port: &str, db: &str) -> String {
    let auth = match (user.is_empty(), pass.is_empty()) {
        (true, true) => String::new(),
        (false, true) => format!("{user}@"),
        (true, false) => format!(":{pass}@"),
        (false, false) => format!("{user}:{pass}@"),
    };
    let db_part = if db.is_empty() {
        String::new()
    } else {
        format!("/{db}")
    };
    format!("{scheme}://{auth}{host}:{port}{db_part}")
}

fn derive_profile_display_name(kind: DbEngineKind, target: &str, env_key: &str) -> String {
    if kind == DbEngineKind::Sqlite {
        return Path::new(target)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("SQLite")
            .to_string();
    }
    let parsed = parse_db_uri(kind, target);
    if !parsed.database.is_empty() {
        format!("{} ({})", kind.short_badge(), parsed.database)
    } else if !parsed.host.is_empty() {
        format!("{} ({}:{})", kind.short_badge(), parsed.host, parsed.port)
    } else {
        format!("{} ({env_key})", kind.short_badge())
    }
}

fn engine_key(k: DbEngineKind) -> u8 {
    match k {
        DbEngineKind::Sqlite => 1,
        DbEngineKind::Postgres => 2,
        DbEngineKind::Mysql => 3,
        DbEngineKind::Redis => 4,
    }
}

fn normalize_target_key(kind: DbEngineKind, target: &str) -> String {
    if kind == DbEngineKind::Sqlite {
        let s = target.replace('\\', "/");
        #[cfg(target_os = "windows")]
        return s.to_ascii_lowercase();
        #[cfg(not(target_os = "windows"))]
        return s;
    }
    target.trim().to_string()
}

// ============================================================================
// Connection URI Parser
// ============================================================================

#[derive(Debug, Clone)]
pub struct ParsedDbUri {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: String,
}

pub fn parse_db_uri(kind: DbEngineKind, target: &str) -> ParsedDbUri {
    let default_port = kind.default_port();
    let trimmed = target.trim();
    let no_scheme = trimmed
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or(trimmed);

    let (auth_host, db_and_query) = match no_scheme.split_once('/') {
        Some((left, right)) => (left, right),
        None => (no_scheme, ""),
    };
    let database = db_and_query
        .split('?')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();

    let (user_pass, host_port) = match auth_host.rsplit_once('@') {
        Some((up, hp)) => (Some(up), hp),
        None => (None, auth_host),
    };

    let (user, password) = match user_pass {
        Some(up) => match up.split_once(':') {
            Some((u, p)) => (u.to_string(), p.to_string()),
            None => (up.to_string(), String::new()),
        },
        None => (String::new(), String::new()),
    };

    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        if let Some((h, p_str)) = rest.split_once(']') {
            let p = p_str
                .strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(default_port);
            (h.to_string(), p)
        } else {
            (host_port.to_string(), default_port)
        }
    } else if let Some((h, p_str)) = host_port.rsplit_once(':') {
        if let Ok(p) = p_str.parse::<u16>() {
            (h.to_string(), p)
        } else {
            (host_port.to_string(), default_port)
        }
    } else {
        (host_port.to_string(), default_port)
    };

    ParsedDbUri {
        host: if host.is_empty() {
            "127.0.0.1".to_string()
        } else {
            host
        },
        port,
        user,
        password,
        database,
    }
}

// ============================================================================
// SQL Builders & Exporters (Safe Quoting & Escaping)
// ============================================================================

pub fn sql_literal(val: Option<&str>) -> String {
    match val {
        None => "NULL".to_string(),
        Some(s) => format!("'{}'", s.replace('\'', "''")),
    }
}

fn quote_redis_arg(s: &str) -> String {
    if s.is_empty() || s.contains(char::is_whitespace) || s.contains('"') {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        s.to_string()
    }
}

pub fn build_table_browse_query(
    kind: DbEngineKind,
    table: &str,
    where_filter: &str,
    sort_col: Option<&str>,
    sort_desc: bool,
    limit: usize,
    offset: usize,
    columns: Option<&[String]>,
) -> String {
    if kind == DbEngineKind::Redis {
        return format!("TYPE {}", quote_redis_arg(table));
    }
    let qt = kind.quote_ident(table);
    let mut sql = format!("SELECT * FROM {qt}");

    let trimmed_filter = where_filter.trim();
    if !trimmed_filter.is_empty() {
        let lower = trimmed_filter.to_ascii_lowercase();
        if trimmed_filter.contains('=')
            || trimmed_filter.contains('>')
            || trimmed_filter.contains('<')
            || lower.contains(" like ")
            || lower.contains(" is ")
            || lower.contains(" in ")
        {
            sql.push_str(&format!(" WHERE {trimmed_filter}"));
        } else if let Some(cols) = columns.filter(|c| !c.is_empty()) {
            let pat = format!("%{}%", trimmed_filter.replace('\'', "''"));
            let preds: Vec<String> = cols
                .iter()
                .take(8)
                .map(|c| {
                    let qc = kind.quote_ident(c);
                    match kind {
                        DbEngineKind::Postgres => format!("CAST({qc} AS TEXT) ILIKE '{pat}'"),
                        _ => format!("CAST({qc} AS CHAR) LIKE '{pat}'"),
                    }
                })
                .collect();
            // SQLite CAST(... AS TEXT) works universally
            let preds = if kind == DbEngineKind::Sqlite {
                cols.iter()
                    .take(8)
                    .map(|c| {
                        format!(
                            "CAST({} AS TEXT) LIKE '{pat}'",
                            kind.quote_ident(c)
                        )
                    })
                    .collect::<Vec<_>>()
            } else {
                preds
            };
            sql.push_str(&format!(" WHERE ({})", preds.join(" OR ")));
        }
    }

    if let Some(sc) = sort_col {
        let dir = if sort_desc { "DESC" } else { "ASC" };
        sql.push_str(&format!(" ORDER BY {} {dir}", kind.quote_ident(sc)));
    }
    sql.push_str(&format!(" LIMIT {limit} OFFSET {offset};"));
    sql
}

fn build_row_where_clause(
    kind: DbEngineKind,
    columns: &[String],
    row: &[String],
    nulls: &[bool],
    pk_cols: &[String],
) -> Option<String> {
    if columns.is_empty() || row.len() != columns.len() {
        return None;
    }
    let mut predicates = Vec::new();
    if !pk_cols.is_empty() {
        for pk in pk_cols {
            if let Some(idx) = columns.iter().position(|c| c == pk) {
                let qc = kind.quote_ident(pk);
                if nulls.get(idx).copied().unwrap_or(false) {
                    predicates.push(format!("{qc} IS NULL"));
                } else {
                    predicates.push(format!("{qc} = {}", sql_literal(Some(&row[idx]))));
                }
            }
        }
    }
    if predicates.is_empty() {
        for (idx, col) in columns.iter().enumerate() {
            let qc = kind.quote_ident(col);
            if nulls.get(idx).copied().unwrap_or(false) {
                predicates.push(format!("{qc} IS NULL"));
            } else {
                predicates.push(format!("{qc} = {}", sql_literal(Some(&row[idx]))));
            }
        }
    }
    if predicates.is_empty() {
        None
    } else {
        Some(predicates.join(" AND "))
    }
}

pub fn build_update_cell_sql(
    kind: DbEngineKind,
    table: &str,
    columns: &[String],
    old_row: &[String],
    old_nulls: &[bool],
    pk_cols: &[String],
    target_col_idx: usize,
    new_val: Option<&str>,
) -> Option<String> {
    let target_col = columns.get(target_col_idx)?;
    let where_clause = build_row_where_clause(kind, columns, old_row, old_nulls, pk_cols)?;
    let qt = kind.quote_ident(table);
    let qc = kind.quote_ident(target_col);
    let lit = sql_literal(new_val);
    if kind == DbEngineKind::Sqlite && pk_cols.is_empty() {
        // SQLite UPDATE does not support LIMIT unless compiled with SQLITE_ENABLE_UPDATE_DELETE_LIMIT;
        // match via rowid subquery for safety when table has no PK.
        Some(format!(
            "UPDATE {qt} SET {qc} = {lit} WHERE rowid = (SELECT rowid FROM {qt} WHERE {where_clause} LIMIT 1);"
        ))
    } else {
        Some(format!("UPDATE {qt} SET {qc} = {lit} WHERE {where_clause};"))
    }
}

pub fn build_insert_row_sql(
    kind: DbEngineKind,
    table: &str,
    columns: &[String],
    values: &[Option<String>],
) -> String {
    let qt = kind.quote_ident(table);
    if columns.is_empty() {
        return match kind {
            DbEngineKind::Sqlite | DbEngineKind::Postgres => {
                format!("INSERT INTO {qt} DEFAULT VALUES;")
            }
            DbEngineKind::Mysql => format!("INSERT INTO {qt} () VALUES ();"),
            DbEngineKind::Redis => String::new(),
        };
    }
    let cols_sql: Vec<String> = columns.iter().map(|c| kind.quote_ident(c)).collect();
    let vals_sql: Vec<String> = values.iter().map(|v| sql_literal(v.as_deref())).collect();
    format!(
        "INSERT INTO {qt} ({}) VALUES ({});",
        cols_sql.join(", "),
        vals_sql.join(", ")
    )
}

pub fn build_delete_row_sql(
    kind: DbEngineKind,
    table: &str,
    columns: &[String],
    row: &[String],
    row_nulls: &[bool],
    pk_cols: &[String],
) -> Option<String> {
    let where_clause = build_row_where_clause(kind, columns, row, row_nulls, pk_cols)?;
    let qt = kind.quote_ident(table);
    if kind == DbEngineKind::Sqlite && pk_cols.is_empty() {
        Some(format!(
            "DELETE FROM {qt} WHERE rowid = (SELECT rowid FROM {qt} WHERE {where_clause} LIMIT 1);"
        ))
    } else {
        Some(format!("DELETE FROM {qt} WHERE {where_clause};"))
    }
}

pub fn build_create_table_sql(
    kind: DbEngineKind,
    table_name: &str,
    cols: &[(String, String, bool, bool, String)],
) -> String {
    let qt = kind.quote_ident(table_name);
    let mut defs = Vec::new();
    let pk_count = cols.iter().filter(|c| c.2).count();
    for (name, dtype, is_pk, not_null, default_val) in cols {
        let mut line = format!("  {} {}", kind.quote_ident(name), dtype);
        if *is_pk && pk_count == 1 {
            line.push_str(" PRIMARY KEY");
            if kind == DbEngineKind::Sqlite && dtype.eq_ignore_ascii_case("INTEGER") {
                line.push_str(" AUTOINCREMENT");
            }
        } else if *not_null {
            line.push_str(" NOT NULL");
        }
        if !default_val.is_empty() {
            line.push_str(&format!(" DEFAULT {default_val}"));
        }
        defs.push(line);
    }
    if pk_count > 1 {
        let pks: Vec<String> = cols
            .iter()
            .filter(|c| c.2)
            .map(|c| kind.quote_ident(&c.0))
            .collect();
        defs.push(format!("  PRIMARY KEY ({})", pks.join(", ")));
    }
    format!("CREATE TABLE {qt} (\n{}\n);", defs.join(",\n"))
}

pub fn build_add_column_sql(
    kind: DbEngineKind,
    table_name: &str,
    col_name: &str,
    col_type: &str,
    nullable: bool,
    default_val: &str,
) -> String {
    let mut sql = format!(
        "ALTER TABLE {} ADD COLUMN {} {}",
        kind.quote_ident(table_name),
        kind.quote_ident(col_name),
        col_type
    );
    if !nullable {
        sql.push_str(" NOT NULL");
    }
    if !default_val.is_empty() {
        sql.push_str(&format!(" DEFAULT {default_val}"));
    }
    sql.push(';');
    sql
}

pub fn export_result_as_csv(res: &DbQueryResult) -> String {
    let csv_cell = |s: &str| -> String {
        if s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r') {
            format!("\"{}\"", s.replace('"', "\"\""))
        } else {
            s.to_string()
        }
    };
    let mut lines = Vec::with_capacity(res.rows.len() + 1);
    if !res.columns.is_empty() {
        lines.push(
            res.columns
                .iter()
                .map(|c| csv_cell(c))
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    for (r_idx, row) in res.rows.iter().enumerate() {
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(c_idx, val)| {
                if res.is_null(r_idx, c_idx) {
                    String::new()
                } else {
                    csv_cell(val)
                }
            })
            .collect();
        lines.push(cells.join(","));
    }
    lines.join("\n")
}

// ============================================================================
// Query Execution, Introspection & Pure-Rust Redis RESP2 Client
// ============================================================================

pub fn test_connection_blocking(profile: &DbConnectionProfile) -> (bool, String) {
    let started = Instant::now();
    let res = match profile.kind {
        DbEngineKind::Sqlite => {
            execute_sqlite_query(&profile.target, "SELECT sqlite_version() AS version;", started)
        }
        DbEngineKind::Postgres => execute_db_query_blocking(profile, "SELECT version();"),
        DbEngineKind::Mysql => execute_db_query_blocking(profile, "SELECT VERSION();"),
        DbEngineKind::Redis => execute_redis_query(&profile.target, "PING", started),
    };
    if let Some(err) = res.error {
        (false, err)
    } else {
        let ver = res
            .rows
            .first()
            .and_then(|r| r.first())
            .cloned()
            .unwrap_or_else(|| "Connected".to_string());
        (true, format!("OK ({}ms): {ver}", res.duration_ms))
    }
}

pub fn fetch_tables_blocking(profile: &DbConnectionProfile) -> (Vec<DbTableEntry>, DbQueryResult) {
    let started = Instant::now();
    if profile.kind == DbEngineKind::Redis {
        return fetch_redis_keys_blocking(&profile.target, started);
    }
    let res = execute_db_query_blocking(profile, profile.kind.default_query());
    let mut tables = Vec::new();
    if res.error.is_none() {
        for row in &res.rows {
            let Some(name) = row.first().filter(|s| !s.is_empty()) else {
                continue;
            };
            let kind_str = row.get(1).map(|s| s.to_ascii_uppercase()).unwrap_or_default();
            let obj_kind = if kind_str.contains("VIEW") {
                DbObjectKind::View
            } else {
                DbObjectKind::Table
            };
            let hint = if obj_kind == DbObjectKind::View {
                "VIEW".to_string()
            } else {
                "TABLE".to_string()
            };
            tables.push(DbTableEntry {
                name: name.clone(),
                kind: obj_kind,
                meta_hint: hint,
            });
        }
    }
    (tables, res)
}

pub fn fetch_table_schema_blocking(profile: &DbConnectionProfile, table: &str) -> DbTableSchema {
    let mut schema = DbTableSchema {
        table_name: table.to_string(),
        ..Default::default()
    };
    match profile.kind {
        DbEngineKind::Sqlite => {
            let qt = DbEngineKind::Sqlite.quote_ident(table);
            let cols_res = execute_db_query_blocking(profile, &format!("PRAGMA table_info({qt});"));
            if cols_res.error.is_none() {
                for r in &cols_res.rows {
                    // cid, name, type, notnull, dflt_value, pk
                    let name = r.get(1).cloned().unwrap_or_default();
                    let data_type = r.get(2).cloned().unwrap_or_default();
                    let notnull = r.get(3).is_some_and(|v| v == "1");
                    let dflt = r
                        .get(4)
                        .filter(|v| !v.is_empty() && v.as_str() != "NULL")
                        .cloned();
                    let pk = r.get(5).is_some_and(|v| v != "0");
                    schema.columns.push(DbColumnInfo {
                        name,
                        data_type,
                        nullable: !notnull && !pk,
                        default_value: dflt,
                        is_primary_key: pk,
                        extra: if pk { "PK".to_string() } else { String::new() },
                    });
                }
            }
            let fk_res =
                execute_db_query_blocking(profile, &format!("PRAGMA foreign_key_list({qt});"));
            if fk_res.error.is_none() {
                for r in &fk_res.rows {
                    // id, seq, table, from, to, ...
                    schema.foreign_keys.push(DbForeignKeyInfo {
                        column: r.get(3).cloned().unwrap_or_default(),
                        ref_table: r.get(2).cloned().unwrap_or_default(),
                        ref_column: r.get(4).cloned().unwrap_or_default(),
                    });
                }
            }
            let idx_res = execute_db_query_blocking(profile, &format!("PRAGMA index_list({qt});"));
            if idx_res.error.is_none() {
                for r in &idx_res.rows {
                    let iname = r.get(1).cloned().unwrap_or_default();
                    let unique = r.get(2).is_some_and(|v| v == "1");
                    let info_res = execute_db_query_blocking(
                        profile,
                        &format!("PRAGMA index_info({});", DbEngineKind::Sqlite.quote_ident(&iname)),
                    );
                    let cols = info_res
                        .rows
                        .iter()
                        .filter_map(|ir| ir.get(2).cloned())
                        .collect::<Vec<_>>()
                        .join(", ");
                    schema.indexes.push(DbIndexInfo {
                        name: iname,
                        unique,
                        columns: cols,
                    });
                }
            }
            let ddl_res = execute_db_query_blocking(
                profile,
                &format!(
                    "SELECT sql FROM sqlite_master WHERE name = {};",
                    sql_literal(Some(table))
                ),
            );
            schema.ddl = ddl_res
                .rows
                .first()
                .and_then(|r| r.first())
                .cloned()
                .unwrap_or_default();
        }
        DbEngineKind::Postgres => {
            let lit = sql_literal(Some(table));
            let sql = format!(
                "SELECT c.column_name, c.data_type, c.is_nullable, COALESCE(c.column_default, ''), \
                 CASE WHEN tc.constraint_type = 'PRIMARY KEY' THEN '1' ELSE '0' END \
                 FROM information_schema.columns c \
                 LEFT JOIN information_schema.key_column_usage kcu \
                   ON c.table_schema = kcu.table_schema AND c.table_name = kcu.table_name AND c.column_name = kcu.column_name \
                 LEFT JOIN information_schema.table_constraints tc \
                   ON kcu.constraint_name = tc.constraint_name AND tc.constraint_type = 'PRIMARY KEY' \
                 WHERE c.table_schema = 'public' AND c.table_name = {lit} \
                 ORDER BY c.ordinal_position;"
            );
            let res = execute_db_query_blocking(profile, &sql);
            for r in &res.rows {
                let is_pk = r.get(4).is_some_and(|v| v == "1");
                schema.columns.push(DbColumnInfo {
                    name: r.first().cloned().unwrap_or_default(),
                    data_type: r.get(1).cloned().unwrap_or_default(),
                    nullable: r.get(2).is_some_and(|v| v.eq_ignore_ascii_case("YES")),
                    default_value: r.get(3).filter(|v| !v.is_empty() && v.as_str() != "NULL").cloned(),
                    is_primary_key: is_pk,
                    extra: if is_pk { "PK".to_string() } else { String::new() },
                });
            }
            let idx_res = execute_db_query_blocking(
                profile,
                &format!("SELECT indexname, indexdef FROM pg_indexes WHERE schemaname='public' AND tablename={lit};"),
            );
            for r in &idx_res.rows {
                let def = r.get(1).cloned().unwrap_or_default();
                schema.indexes.push(DbIndexInfo {
                    name: r.first().cloned().unwrap_or_default(),
                    unique: def.to_ascii_uppercase().contains("UNIQUE"),
                    columns: def,
                });
            }
            schema.ddl = reconstruct_ddl(DbEngineKind::Postgres, &schema);
        }
        DbEngineKind::Mysql => {
            let qt = DbEngineKind::Mysql.quote_ident(table);
            let res = execute_db_query_blocking(profile, &format!("SHOW FULL COLUMNS FROM {qt};"));
            for r in &res.rows {
                // Field, Type, Collation, Null, Key, Default, Extra
                let key = r.get(4).cloned().unwrap_or_default();
                let is_pk = key.eq_ignore_ascii_case("PRI");
                schema.columns.push(DbColumnInfo {
                    name: r.first().cloned().unwrap_or_default(),
                    data_type: r.get(1).cloned().unwrap_or_default(),
                    nullable: r.get(3).is_some_and(|v| v.eq_ignore_ascii_case("YES")),
                    default_value: r.get(5).filter(|v| !v.is_empty() && v.as_str() != "NULL").cloned(),
                    is_primary_key: is_pk,
                    extra: r.get(6).cloned().unwrap_or_default(),
                });
            }
            let ddl_res = execute_db_query_blocking(profile, &format!("SHOW CREATE TABLE {qt};"));
            schema.ddl = ddl_res
                .rows
                .first()
                .and_then(|r| r.get(1))
                .cloned()
                .unwrap_or_else(|| reconstruct_ddl(DbEngineKind::Mysql, &schema));
        }
        DbEngineKind::Redis => {
            schema.columns.push(DbColumnInfo {
                name: "key".to_string(),
                data_type: "string".to_string(),
                nullable: false,
                default_value: None,
                is_primary_key: true,
                extra: "Redis Key".to_string(),
            });
            schema.ddl = format!("-- Redis Key: {table}");
        }
    }
    schema
}

fn reconstruct_ddl(kind: DbEngineKind, schema: &DbTableSchema) -> String {
    let qt = kind.quote_ident(&schema.table_name);
    let cols: Vec<String> = schema
        .columns
        .iter()
        .map(|c| {
            let mut s = format!("  {} {}", kind.quote_ident(&c.name), c.data_type);
            if c.is_primary_key {
                s.push_str(" PRIMARY KEY");
            } else if !c.nullable {
                s.push_str(" NOT NULL");
            }
            if let Some(d) = &c.default_value {
                s.push_str(&format!(" DEFAULT {d}"));
            }
            s
        })
        .collect();
    format!("CREATE TABLE {qt} (\n{}\n);", cols.join(",\n"))
}

pub fn execute_db_query_blocking(profile: &DbConnectionProfile, query: &str) -> DbQueryResult {
    let started = Instant::now();
    match profile.kind {
        DbEngineKind::Sqlite => execute_sqlite_query(&profile.target, query, started),
        DbEngineKind::Postgres => execute_postgres_query(profile, query, started),
        DbEngineKind::Mysql => execute_mysql_query(profile, query, started),
        DbEngineKind::Redis => execute_redis_query(&profile.target, query, started),
    }
}

fn execute_postgres_query(
    profile: &DbConnectionProfile,
    query: &str,
    started: Instant,
) -> DbQueryResult {
    let parsed = parse_db_uri(DbEngineKind::Postgres, &profile.target);
    let port_str = parsed.port.to_string();
    let mut cmd = Command::new("psql");
    if !parsed.password.is_empty() {
        cmd.env("PGPASSWORD", &parsed.password);
    }
    cmd.arg("-h").arg(&parsed.host).arg("-p").arg(&port_str);
    if !parsed.user.is_empty() {
        cmd.arg("-U").arg(&parsed.user);
    }
    if !parsed.database.is_empty() {
        cmd.arg("-d").arg(&parsed.database);
    }
    cmd.args(["-v", "ON_ERROR_STOP=1", "-P", "null=NULL", "-F", "\t", "-A", "-c", query])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    match cmd.output() {
        Ok(out) => parse_tsv_db_output(out.status.success(), &out.stdout, &out.stderr, started),
        Err(err) => {
            if let Some(container) = &profile.docker_container {
                let mut dcmd = Command::new("docker");
                dcmd.arg("exec");
                if !parsed.password.is_empty() {
                    dcmd.arg("-e").arg(format!("PGPASSWORD={}", parsed.password));
                }
                dcmd.arg(container).arg("psql");
                if !parsed.user.is_empty() {
                    dcmd.arg("-U").arg(&parsed.user);
                }
                if !parsed.database.is_empty() {
                    dcmd.arg("-d").arg(&parsed.database);
                }
                dcmd.args(["-v", "ON_ERROR_STOP=1", "-P", "null=NULL", "-F", "\t", "-A", "-c", query])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                #[cfg(target_os = "windows")]
                {
                    dcmd.creation_flags(CREATE_NO_WINDOW);
                }
                if let Ok(out) = dcmd.output() {
                    return parse_tsv_db_output(
                        out.status.success(),
                        &out.stdout,
                        &out.stderr,
                        started,
                    );
                }
            }
            DbQueryResult {
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(format!("`psql` not available ({err})")),
                ..Default::default()
            }
        }
    }
}

fn execute_mysql_query(
    profile: &DbConnectionProfile,
    query: &str,
    started: Instant,
) -> DbQueryResult {
    let parsed = parse_db_uri(DbEngineKind::Mysql, &profile.target);
    let port_str = parsed.port.to_string();
    let mut cmd = Command::new("mysql");
    if !parsed.password.is_empty() {
        cmd.env("MYSQL_PWD", &parsed.password);
    }
    cmd.arg("-h")
        .arg(&parsed.host)
        .arg("-P")
        .arg(&port_str)
        .arg("--default-character-set=utf8mb4");
    if !parsed.user.is_empty() {
        cmd.arg("-u").arg(&parsed.user);
    }
    if !parsed.database.is_empty() {
        cmd.arg(&parsed.database);
    }
    cmd.args(["-B", "-e", query])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    match cmd.output() {
        Ok(out) => parse_tsv_db_output(out.status.success(), &out.stdout, &out.stderr, started),
        Err(err) => {
            if let Some(container) = &profile.docker_container {
                let mut dcmd = Command::new("docker");
                dcmd.arg("exec");
                if !parsed.password.is_empty() {
                    dcmd.arg("-e").arg(format!("MYSQL_PWD={}", parsed.password));
                }
                dcmd.arg(container)
                    .arg("mysql")
                    .arg("--default-character-set=utf8mb4");
                if !parsed.user.is_empty() {
                    dcmd.arg("-u").arg(&parsed.user);
                }
                if !parsed.database.is_empty() {
                    dcmd.arg(&parsed.database);
                }
                dcmd.args(["-B", "-e", query])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                #[cfg(target_os = "windows")]
                {
                    dcmd.creation_flags(CREATE_NO_WINDOW);
                }
                if let Ok(out) = dcmd.output() {
                    return parse_tsv_db_output(
                        out.status.success(),
                        &out.stdout,
                        &out.stderr,
                        started,
                    );
                }
            }
            DbQueryResult {
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(format!("`mysql` not available ({err})")),
                ..Default::default()
            }
        }
    }
}

fn execute_sqlite_query(target: &str, query: &str, started: Instant) -> DbQueryResult {
    // 1) Prefer Python's built-in sqlite3 first when available because it returns exact JSON
    //    with NULL masks, rowcount, and multi-statement support without TSV escaping issues.
    let py_script = r#"import json, sqlite3, sys
db, sql = sys.argv[1], sys.argv[2]
con = sqlite3.connect(db)
cur = con.cursor()
stmts = [s.strip() for s in sql.split(';') if s.strip()]
if len(stmts) > 1 and not any(stmts[-1].upper().startswith(k) for k in ('SELECT','PRAGMA','WITH','EXPLAIN')):
    con.executescript(sql)
    con.commit()
    print(json.dumps({"columns": [], "rows": [], "nulls": [], "rowcount": max(cur.rowcount, 0)}))
else:
    if len(stmts) > 1:
        con.executescript(';\n'.join(stmts[:-1]) + ';')
        cur.execute(stmts[-1])
    else:
        cur.execute(sql)
    cols = [d[0] for d in (cur.description or [])]
    fetched = cur.fetchall() if cur.description else []
    rows = [[str(c) if c is not None else "NULL" for c in r] for r in fetched]
    nulls = [[c is None for c in r] for r in fetched]
    rc = cur.rowcount if cur.description is None and cur.rowcount >= 0 else len(rows)
    con.commit()
    print(json.dumps({"columns": cols, "rows": rows, "nulls": nulls, "rowcount": rc}))
"#;
    for py_bin in ["py", "python3", "python"] {
        let mut cmd = Command::new(py_bin);
        cmd.args(["-c", py_script, target, query])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(target_os = "windows")]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(out) = cmd.output() {
            let elapsed = started.elapsed().as_millis() as u64;
            if out.status.success() {
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                    let columns: Vec<String> = val
                        .get("columns")
                        .and_then(|c| c.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let rows: Vec<Vec<String>> = val
                        .get("rows")
                        .and_then(|r| r.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|row| row.as_array())
                                .map(|cells| {
                                    cells
                                        .iter()
                                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                                        .collect()
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let null_cells: Vec<Vec<bool>> = val
                        .get("nulls")
                        .and_then(|r| r.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|row| row.as_array())
                                .map(|cells| {
                                    cells.iter().map(|x| x.as_bool().unwrap_or(false)).collect()
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let rowcount = val
                        .get("rowcount")
                        .and_then(|v| v.as_u64())
                        .map(|v| v as usize);
                    let count = rows.len();
                    let msg = if columns.is_empty() {
                        format!(
                            "OK ({} row(s) affected in {elapsed}ms)",
                            rowcount.unwrap_or(0)
                        )
                    } else {
                        format!("{count} row(s) returned in {elapsed}ms")
                    };
                    return DbQueryResult {
                        columns,
                        rows,
                        null_cells,
                        duration_ms: elapsed,
                        affected_rows: rowcount,
                        status_message: msg,
                        error: None,
                    };
                }
            } else {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let is_stub = err.is_empty()
                    || err.contains("Microsoft Store")
                    || err.contains("WindowsApps")
                    || err.contains("was not found");
                if !is_stub {
                    return DbQueryResult {
                        duration_ms: elapsed,
                        error: Some(err),
                        ..Default::default()
                    };
                }
            }
        }
    }

    // 2) Fallback to `sqlite3` CLI
    let mut cli = Command::new("sqlite3");
    cli.args(["-header", "-separator", "\t", "-nullvalue", "NULL", target, query])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        cli.creation_flags(CREATE_NO_WINDOW);
    }
    if let Ok(out) = cli.output() {
        return parse_tsv_db_output(out.status.success(), &out.stdout, &out.stderr, started);
    }

    DbQueryResult {
        duration_ms: started.elapsed().as_millis() as u64,
        error: Some("Neither `python` nor `sqlite3` is installed in PATH.".to_string()),
        ..Default::default()
    }
}

fn parse_tsv_db_output(
    ok: bool,
    stdout: &[u8],
    stderr: &[u8],
    started: Instant,
) -> DbQueryResult {
    let elapsed = started.elapsed().as_millis() as u64;
    if !ok {
        let err = String::from_utf8_lossy(stderr).trim().to_string();
        return DbQueryResult {
            duration_ms: elapsed,
            error: Some(if err.is_empty() {
                "Query failed".to_string()
            } else {
                err
            }),
            ..Default::default()
        };
    }
    let text = String::from_utf8_lossy(stdout);
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let Some(header) = lines.next() else {
        return DbQueryResult {
            duration_ms: elapsed,
            status_message: format!("OK ({elapsed}ms)"),
            ..Default::default()
        };
    };
    let columns: Vec<String> = header.split('\t').map(|s| s.to_string()).collect();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut null_cells: Vec<Vec<bool>> = Vec::new();
    for line in lines {
        let cells: Vec<String> = line.split('\t').map(|s| s.to_string()).collect();
        let nulls: Vec<bool> = cells.iter().map(|s| s == "NULL").collect();
        rows.push(cells);
        null_cells.push(nulls);
    }
    let count = rows.len();
    DbQueryResult {
        columns,
        rows,
        null_cells,
        duration_ms: elapsed,
        affected_rows: Some(count),
        status_message: format!("{count} row(s) returned in {elapsed}ms"),
        error: None,
    }
}

// ============================================================================
// Pure-Rust Redis RESP2 TCP Client
// ============================================================================

fn split_redis_args(cmd: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    for ch in cmd.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quote.is_some() {
            escaped = true;
            continue;
        }
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            } else {
                cur.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
        } else if ch.is_whitespace() {
            if !cur.is_empty() {
                args.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    args
}

#[derive(Debug, Clone)]
enum RespValue {
    Simple(String),
    Error(String),
    Integer(i64),
    Bulk(Option<String>),
    Array(Vec<RespValue>),
}

impl RespValue {
    fn as_display(&self) -> String {
        match self {
            Self::Simple(s) => s.clone(),
            Self::Error(e) => format!("ERR: {e}"),
            Self::Integer(i) => i.to_string(),
            Self::Bulk(Some(s)) => s.clone(),
            Self::Bulk(None) => "NULL".to_string(),
            Self::Array(items) => items
                .iter()
                .map(|x| x.as_display())
                .collect::<Vec<_>>()
                .join(", "),
        }
    }
}

fn write_resp_command(stream: &mut TcpStream, args: &[&str]) -> std::io::Result<()> {
    let mut buf = format!("*{}\r\n", args.len()).into_bytes();
    for a in args {
        buf.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        buf.extend_from_slice(a.as_bytes());
        buf.extend_from_slice(b"\r\n");
    }
    stream.write_all(&buf)
}

fn read_resp_value<R: BufRead>(reader: &mut R) -> Result<RespValue, String> {
    let mut line = String::new();
    let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("Unexpected EOF from Redis".to_string());
    }
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let (prefix, rest) = trimmed.split_at(1);
    match prefix {
        "+" => Ok(RespValue::Simple(rest.to_string())),
        "-" => Ok(RespValue::Error(rest.to_string())),
        ":" => Ok(RespValue::Integer(rest.parse::<i64>().unwrap_or(0))),
        "$" => {
            let len = rest.parse::<isize>().map_err(|e| e.to_string())?;
            if len < 0 {
                return Ok(RespValue::Bulk(None));
            }
            let mut data = vec![0u8; len as usize];
            reader.read_exact(&mut data).map_err(|e| e.to_string())?;
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
            Ok(RespValue::Bulk(Some(
                String::from_utf8_lossy(&data).to_string(),
            )))
        }
        "*" => {
            let count = rest.parse::<isize>().map_err(|e| e.to_string())?;
            if count < 0 {
                return Ok(RespValue::Array(Vec::new()));
            }
            let mut items = Vec::with_capacity(count as usize);
            for _ in 0..count {
                items.push(read_resp_value(reader)?);
            }
            Ok(RespValue::Array(items))
        }
        _ => Err(format!("Invalid RESP prefix: {trimmed}")),
    }
}

fn connect_redis(target: &str) -> Result<(TcpStream, ParsedDbUri), String> {
    let parsed = parse_db_uri(DbEngineKind::Redis, target);
    let addr_str = format!("{}:{}", parsed.host, parsed.port);
    let addrs: Vec<SocketAddr> = addr_str
        .to_socket_addrs()
        .map_err(|e| format!("Resolve {addr_str} failed: {e}"))?
        .collect();
    let addr = addrs
        .first()
        .copied()
        .ok_or_else(|| format!("No socket address for {addr_str}"))?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .map_err(|e| format!("Redis connect {addr_str} failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    if !parsed.password.is_empty() {
        write_resp_command(&mut stream, &["AUTH", &parsed.password]).map_err(|e| e.to_string())?;
        let mut r = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
        if let RespValue::Error(e) = read_resp_value(&mut r)? {
            return Err(format!("Redis AUTH failed: {e}"));
        }
    }
    if !parsed.database.is_empty() {
        if let Ok(db_num) = parsed.database.parse::<usize>() {
            write_resp_command(&mut stream, &["SELECT", &db_num.to_string()])
                .map_err(|e| e.to_string())?;
            let mut r = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
            if let RespValue::Error(e) = read_resp_value(&mut r)? {
                return Err(format!("Redis SELECT failed: {e}"));
            }
        }
    }
    Ok((stream, parsed))
}

fn execute_redis_query(target: &str, query: &str, started: Instant) -> DbQueryResult {
    let args = split_redis_args(query);
    if args.is_empty() {
        return DbQueryResult::default();
    }
    let (mut stream, _) = match connect_redis(target) {
        Ok(s) => s,
        Err(e) => {
            return DbQueryResult {
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(e),
                ..Default::default()
            };
        }
    };
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    if let Err(e) = write_resp_command(&mut stream, &arg_refs) {
        return DbQueryResult {
            duration_ms: started.elapsed().as_millis() as u64,
            error: Some(e.to_string()),
            ..Default::default()
        };
    }
    let mut reader = BufReader::new(stream);
    match read_resp_value(&mut reader) {
        Ok(RespValue::Error(e)) => DbQueryResult {
            duration_ms: started.elapsed().as_millis() as u64,
            error: Some(e),
            ..Default::default()
        },
        Ok(val) => {
            let elapsed = started.elapsed().as_millis() as u64;
            let (columns, rows, null_cells) = match val {
                RespValue::Array(items) => {
                    // SCAN returns [cursor, [keys...]]
                    if args[0].eq_ignore_ascii_case("SCAN") && items.len() == 2 {
                        let cursor = items[0].as_display();
                        let keys = match &items[1] {
                            RespValue::Array(arr) => arr
                                .iter()
                                .map(|k| vec![k.as_display(), cursor.clone()])
                                .collect::<Vec<_>>(),
                            _ => Vec::new(),
                        };
                        (vec!["key".to_string(), "cursor".to_string()], keys, Vec::new())
                    } else {
                        let r = items
                            .into_iter()
                            .enumerate()
                            .map(|(i, v)| vec![i.to_string(), v.as_display()])
                            .collect();
                        (vec!["index".to_string(), "value".to_string()], r, Vec::new())
                    }
                }
                RespValue::Bulk(None) => (
                    vec!["value".to_string()],
                    vec![vec!["NULL".to_string()]],
                    vec![vec![true]],
                ),
                other => (
                    vec!["result".to_string()],
                    vec![vec![other.as_display()]],
                    Vec::new(),
                ),
            };
            let count = rows.len();
            DbQueryResult {
                columns,
                rows,
                null_cells,
                duration_ms: elapsed,
                affected_rows: Some(count),
                status_message: format!("{count} item(s) in {elapsed}ms (RESP2)"),
                error: None,
            }
        }
        Err(e) => DbQueryResult {
            duration_ms: started.elapsed().as_millis() as u64,
            error: Some(e),
            ..Default::default()
        },
    }
}

fn fetch_redis_keys_blocking(target: &str, started: Instant) -> (Vec<DbTableEntry>, DbQueryResult) {
    let (mut stream, _) = match connect_redis(target) {
        Ok(s) => s,
        Err(e) => {
            return (
                Vec::new(),
                DbQueryResult {
                    duration_ms: started.elapsed().as_millis() as u64,
                    error: Some(e),
                    ..Default::default()
                },
            );
        }
    };
    if let Err(e) = write_resp_command(&mut stream, &["SCAN", "0", "COUNT", "150"]) {
        return (
            Vec::new(),
            DbQueryResult {
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(e.to_string()),
                ..Default::default()
            },
        );
    }
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(c) => c,
        Err(e) => {
            return (
                Vec::new(),
                DbQueryResult {
                    duration_ms: started.elapsed().as_millis() as u64,
                    error: Some(e.to_string()),
                    ..Default::default()
                },
            );
        }
    });
    let keys = match read_resp_value(&mut reader) {
        Ok(RespValue::Array(items)) if items.len() == 2 => match &items[1] {
            RespValue::Array(arr) => arr.iter().map(|v| v.as_display()).collect::<Vec<_>>(),
            _ => Vec::new(),
        },
        Ok(RespValue::Error(e)) => {
            return (
                Vec::new(),
                DbQueryResult {
                    duration_ms: started.elapsed().as_millis() as u64,
                    error: Some(e),
                    ..Default::default()
                },
            );
        }
        _ => Vec::new(),
    };
    let mut entries = Vec::with_capacity(keys.len());
    let mut rows = Vec::with_capacity(keys.len());
    for k in &keys {
        let mut kind_label = "key".to_string();
        if write_resp_command(&mut stream, &["TYPE", k]).is_ok() {
            if let Ok(v) = read_resp_value(&mut reader) {
                kind_label = v.as_display();
            }
        }
        entries.push(DbTableEntry {
            name: k.clone(),
            kind: DbObjectKind::RedisKey,
            meta_hint: kind_label.clone(),
        });
        rows.push(vec![k.clone(), kind_label]);
    }
    let elapsed = started.elapsed().as_millis() as u64;
    let count = entries.len();
    (
        entries,
        DbQueryResult {
            columns: vec!["key".to_string(), "type".to_string()],
            rows,
            null_cells: Vec::new(),
            duration_ms: elapsed,
            affected_rows: Some(count),
            status_message: format!("{count} key(s) scanned in {elapsed}ms"),
            error: None,
        },
    )
}

fn inspect_redis_key_blocking(profile: &DbConnectionProfile, key: &str) -> DbQueryResult {
    let started = Instant::now();
    let (mut stream, _) = match connect_redis(&profile.target) {
        Ok(s) => s,
        Err(e) => {
            return DbQueryResult {
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(e),
                ..Default::default()
            };
        }
    };
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(c) => c,
        Err(e) => {
            return DbQueryResult {
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(e.to_string()),
                ..Default::default()
            };
        }
    });
    let _ = write_resp_command(&mut stream, &["TYPE", key]);
    let key_type = read_resp_value(&mut reader)
        .map(|v| v.as_display())
        .unwrap_or_else(|_| "string".to_string());
    let _ = write_resp_command(&mut stream, &["TTL", key]);
    let ttl = read_resp_value(&mut reader)
        .map(|v| v.as_display())
        .unwrap_or_else(|_| "-1".to_string());

    let mut rows = Vec::new();
    match key_type.as_str() {
        "hash" => {
            if write_resp_command(&mut stream, &["HGETALL", key]).is_ok() {
                if let Ok(RespValue::Array(items)) = read_resp_value(&mut reader) {
                    for pair in items.chunks(2) {
                        let f = pair.first().map(|v| v.as_display()).unwrap_or_default();
                        let val = pair.get(1).map(|v| v.as_display()).unwrap_or_default();
                        rows.push(vec!["hash".to_string(), ttl.clone(), f, val]);
                    }
                }
            }
        }
        "list" => {
            if write_resp_command(&mut stream, &["LRANGE", key, "0", "99"]).is_ok() {
                if let Ok(RespValue::Array(items)) = read_resp_value(&mut reader) {
                    for (i, item) in items.iter().enumerate() {
                        rows.push(vec![
                            "list".to_string(),
                            ttl.clone(),
                            i.to_string(),
                            item.as_display(),
                        ]);
                    }
                }
            }
        }
        "set" => {
            if write_resp_command(&mut stream, &["SMEMBERS", key]).is_ok() {
                if let Ok(RespValue::Array(items)) = read_resp_value(&mut reader) {
                    for (i, item) in items.iter().enumerate() {
                        rows.push(vec![
                            "set".to_string(),
                            ttl.clone(),
                            i.to_string(),
                            item.as_display(),
                        ]);
                    }
                }
            }
        }
        "zset" => {
            if write_resp_command(&mut stream, &["ZRANGE", key, "0", "99", "WITHSCORES"]).is_ok() {
                if let Ok(RespValue::Array(items)) = read_resp_value(&mut reader) {
                    for pair in items.chunks(2) {
                        let member = pair.first().map(|v| v.as_display()).unwrap_or_default();
                        let score = pair.get(1).map(|v| v.as_display()).unwrap_or_default();
                        rows.push(vec!["zset".to_string(), ttl.clone(), score, member]);
                    }
                }
            }
        }
        _ => {
            if write_resp_command(&mut stream, &["GET", key]).is_ok() {
                if let Ok(val) = read_resp_value(&mut reader) {
                    rows.push(vec![
                        key_type.clone(),
                        ttl.clone(),
                        key.to_string(),
                        val.as_display(),
                    ]);
                }
            }
        }
    }
    let elapsed = started.elapsed().as_millis() as u64;
    let count = rows.len();
    DbQueryResult {
        columns: vec![
            "type".to_string(),
            "ttl".to_string(),
            "field / key".to_string(),
            "value".to_string(),
        ],
        rows,
        null_cells: Vec::new(),
        duration_ms: elapsed,
        affected_rows: Some(count),
        status_message: format!("Key `{key}` ({key_type}, TTL={ttl}) · {count} entry(s)"),
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    fn make_temp_db_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rust-ai-ide-db-test-{tag}-{}",
            SANDBOX_DB_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn discovers_project_databases_from_sqlite_env_compose_prisma_and_spring() {
        let root = make_temp_db_dir("discover");
        fs::create_dir_all(root.join("data")).unwrap();
        fs::create_dir_all(root.join("prisma")).unwrap();
        fs::create_dir_all(root.join("migrations")).unwrap();
        fs::create_dir_all(root.join("node_modules/ignored")).unwrap();

        fs::write(root.join("data/app.db"), b"SQLite format 3\0").unwrap();
        fs::write(root.join("node_modules/ignored/bad.db"), b"ignore").unwrap();
        fs::write(root.join("migrations/001_init.sql"), "CREATE TABLE t(id INT);").unwrap();
        fs::write(
            root.join(".env"),
            "PG_PASS=secret\nDATABASE_URL=\"postgresql://app:${PG_PASS}@db.local:5433/prod_db\"\nREDIS_URL=redis://:rpass@127.0.0.1:6380/2\n",
        )
        .unwrap();
        fs::write(
            root.join(".env.local"),
            "DB_CONNECTION=mysql\nDB_HOST=127.0.0.1\nDB_PORT=3307\nDB_DATABASE=shop\nDB_USERNAME=admin\nDB_PASSWORD=pw\n",
        )
        .unwrap();
        fs::write(
            root.join("docker-compose.yml"),
            "services:\n  pg:\n    image: postgres:16\n    container_name: my_pg\n    ports:\n      - \"5435:5432\"\n    environment:\n      POSTGRES_USER: dev\n      POSTGRES_PASSWORD: pw\n      POSTGRES_DB: devdb\n",
        )
        .unwrap();
        fs::write(
            root.join("prisma/schema.prisma"),
            "datasource db {\n  provider = \"sqlite\"\n  url = \"file:./dev.sqlite\"\n}\n",
        )
        .unwrap();
        fs::write(root.join("prisma/dev.sqlite"), b"SQLite format 3\0").unwrap();
        fs::write(
            root.join("application.yml"),
            "spring:\n  datasource:\n    url: jdbc:postgresql://localhost:5432/springdb\n",
        )
        .unwrap();

        let mut explorer = DatabaseExplorerState::default();
        explorer.discover_workspace_databases(&root);

        assert!(!explorer.sql_files.is_empty());
        assert!(explorer.profiles.iter().any(|p| {
            p.kind == DbEngineKind::Sqlite
                && p.source == DbDiscoverySource::WorkspaceFile
                && p.target.ends_with("app.db")
        }));
        assert!(!explorer
            .profiles
            .iter()
            .any(|p| p.target.contains("node_modules")));
        assert!(explorer.profiles.iter().any(|p| {
            p.kind == DbEngineKind::Postgres
                && p.source == DbDiscoverySource::EnvFile
                && p.target == "postgresql://app:secret@db.local:5433/prod_db"
        }));
        assert!(explorer.profiles.iter().any(|p| {
            p.kind == DbEngineKind::Mysql
                && p.source == DbDiscoverySource::EnvFile
                && p.target == "mysql://admin:pw@127.0.0.1:3307/shop"
        }));
        assert!(explorer.profiles.iter().any(|p| {
            p.kind == DbEngineKind::Redis
                && p.source == DbDiscoverySource::EnvFile
                && p.target == "redis://:rpass@127.0.0.1:6380/2"
        }));
        assert!(explorer.profiles.iter().any(|p| {
            p.kind == DbEngineKind::Postgres
                && p.source == DbDiscoverySource::DockerCompose
                && p.docker_container.as_deref() == Some("my_pg")
                && p.target == "postgresql://dev:pw@localhost:5435/devdb"
        }));
        assert!(explorer.profiles.iter().any(|p| {
            p.kind == DbEngineKind::Postgres
                && p.source == DbDiscoverySource::ConfigFile
                && p.target == "postgresql://localhost:5432/springdb"
        }));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sql_builders_and_csv_export_escape_properly() {
        let ddl = build_create_table_sql(
            DbEngineKind::Sqlite,
            "users",
            &[
                ("id".to_string(), "INTEGER".to_string(), true, true, String::new()),
                ("name".to_string(), "TEXT".to_string(), false, true, "'anon'".to_string()),
            ],
        );
        assert!(ddl.contains("CREATE TABLE \"users\""));
        assert!(ddl.contains("\"id\" INTEGER PRIMARY KEY AUTOINCREMENT"));
        assert!(ddl.contains("\"name\" TEXT NOT NULL DEFAULT 'anon'"));

        let ins = build_insert_row_sql(
            DbEngineKind::Postgres,
            "users",
            &["name".to_string(), "bio".to_string()],
            &[Some("O'Reilly".to_string()), None],
        );
        assert_eq!(
            ins,
            "INSERT INTO \"users\" (\"name\", \"bio\") VALUES ('O''Reilly', NULL);"
        );

        let upd = build_update_cell_sql(
            DbEngineKind::Sqlite,
            "users",
            &["id".to_string(), "name".to_string()],
            &["1".to_string(), "Alice".to_string()],
            &[false, false],
            &["id".to_string()],
            1,
            Some("Bob"),
        )
        .unwrap();
        assert_eq!(upd, "UPDATE \"users\" SET \"name\" = 'Bob' WHERE \"id\" = '1';");

        let del = build_delete_row_sql(
            DbEngineKind::Sqlite,
            "logs",
            &["msg".to_string()],
            &["hi".to_string()],
            &[false],
            &[],
        )
        .unwrap();
        assert!(del.contains("WHERE rowid = (SELECT rowid FROM \"logs\" WHERE \"msg\" = 'hi' LIMIT 1)"));

        let browse = build_table_browse_query(
            DbEngineKind::Sqlite,
            "users",
            "ali",
            Some("id"),
            true,
            50,
            100,
            Some(&["id".to_string(), "name".to_string()]),
        );
        assert!(browse.contains("CAST(\"name\" AS TEXT) LIKE '%ali%'"));
        assert!(browse.contains("ORDER BY \"id\" DESC LIMIT 50 OFFSET 100;"));

        let res = DbQueryResult {
            columns: vec!["id".to_string(), "note".to_string()],
            rows: vec![
                vec!["1".to_string(), "a, \"b\"".to_string()],
                vec!["2".to_string(), "NULL".to_string()],
            ],
            null_cells: vec![vec![false, false], vec![false, true]],
            ..Default::default()
        };
        assert_eq!(export_result_as_csv(&res), "id,note\n1,\"a, \"\"b\"\"\"\n2,");
    }

    #[test]
    fn sqlite_crud_and_schema_introspection_end_to_end() {
        let dir = make_temp_db_dir("sqlite-crud");
        let db_path = dir.join("test.sqlite");
        let prof = DbConnectionProfile {
            id: "sqlite:test".to_string(),
            name: "test.sqlite".to_string(),
            kind: DbEngineKind::Sqlite,
            target: db_path.to_string_lossy().to_string(),
            source: DbDiscoverySource::WorkspaceFile,
            ..Default::default()
        };

        let create_res = execute_db_query_blocking(
            &prof,
            "CREATE TABLE items (id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL, qty INTEGER);",
        );
        if create_res
            .error
            .as_deref()
            .is_some_and(|e| e.contains("Neither `python` nor `sqlite3`"))
        {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        assert!(create_res.error.is_none(), "{:?}", create_res.error);

        let ins_sql = build_insert_row_sql(
            DbEngineKind::Sqlite,
            "items",
            &["title".to_string(), "qty".to_string()],
            &[Some("Keyboard".to_string()), Some("5".to_string())],
        );
        assert!(execute_db_query_blocking(&prof, &ins_sql).error.is_none());

        let (tables, tbl_res) = fetch_tables_blocking(&prof);
        assert!(tbl_res.error.is_none());
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].name, "items");

        let schema = fetch_table_schema_blocking(&prof, "items");
        assert_eq!(schema.columns.len(), 3);
        assert!(schema.columns[0].is_primary_key);
        assert!(schema.ddl.contains("CREATE TABLE items"));

        let data = execute_db_query_blocking(&prof, "SELECT id, title, qty FROM items;");
        assert_eq!(data.rows.len(), 1);
        assert_eq!(data.rows[0], vec!["1", "Keyboard", "5"]);

        let upd = build_update_cell_sql(
            DbEngineKind::Sqlite,
            "items",
            &data.columns,
            &data.rows[0],
            &[false, false, false],
            &["id".to_string()],
            2,
            Some("9"),
        )
        .unwrap();
        assert!(execute_db_query_blocking(&prof, &upd).error.is_none());

        let data2 = execute_db_query_blocking(&prof, "SELECT qty FROM items WHERE id = 1;");
        assert_eq!(data2.rows[0][0], "9");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn redis_resp2_client_executes_against_tcp_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let mut first = String::new();
                        if reader.read_line(&mut first).unwrap_or(0) == 0 {
                            break;
                        }
                        if let Some(cnt_str) = first.trim().strip_prefix('*') {
                            let cnt: usize = cnt_str.parse().unwrap_or(0);
                            let mut cmd_name = String::new();
                            for i in 0..cnt {
                                let mut len_line = String::new();
                                let _ = reader.read_line(&mut len_line);
                                let mut val_line = String::new();
                                let _ = reader.read_line(&mut val_line);
                                if i == 0 {
                                    cmd_name = val_line.trim().to_ascii_uppercase();
                                }
                            }
                            match cmd_name.as_str() {
                                "SELECT" => {
                                    let _ = stream.write_all(b"+OK\r\n");
                                }
                                "PING" => {
                                    let _ = stream.write_all(b"+PONG\r\n");
                                }
                                "GET" => {
                                    let _ = stream.write_all(b"$5\r\nhello\r\n");
                                }
                                _ => {
                                    let _ = stream.write_all(b"+OK\r\n");
                                }
                            }
                        }
                    }
                }
            }
        });

        let prof = DbConnectionProfile {
            id: "redis:test".to_string(),
            name: "Redis Test".to_string(),
            kind: DbEngineKind::Redis,
            target: format!("redis://{addr}/0"),
            ..Default::default()
        };
        let (ok, msg) = test_connection_blocking(&prof);
        assert!(ok, "{msg}");
        assert!(msg.contains("PONG"));

        let get_res = execute_db_query_blocking(&prof, "GET greeting");
        assert!(get_res.error.is_none());
        assert_eq!(get_res.rows[0][0], "hello");
        let _ = server.join();
    }
}

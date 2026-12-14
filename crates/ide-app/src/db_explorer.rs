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
    MariaDb,
    Redis,
    MongoDb,
    Mssql,
    ClickHouse,
    Oracle,
    DuckDb,
}

#[allow(dead_code)]
impl DbEngineKind {
    pub fn all() -> &'static [DbEngineKind] {
        &[
            Self::Postgres,
            Self::Mysql,
            Self::MariaDb,
            Self::Sqlite,
            Self::Redis,
            Self::MongoDb,
            Self::Mssql,
            Self::ClickHouse,
            Self::Oracle,
            Self::DuckDb,
        ]
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Sqlite => "SQLite",
            Self::Postgres => "PostgreSQL",
            Self::Mysql => "MySQL",
            Self::MariaDb => "MariaDB",
            Self::Redis => "Redis",
            Self::MongoDb => "MongoDB",
            Self::Mssql => "SQL Server",
            Self::ClickHouse => "ClickHouse",
            Self::Oracle => "Oracle",
            Self::DuckDb => "DuckDB",
        }
    }

    pub fn short_badge(&self) -> &'static str {
        match self {
            Self::Sqlite => "SQLite",
            Self::Postgres => "PG",
            Self::Mysql => "MySQL",
            Self::MariaDb => "MariaDB",
            Self::Redis => "Redis",
            Self::MongoDb => "Mongo",
            Self::Mssql => "MSSQL",
            Self::ClickHouse => "CH",
            Self::Oracle => "Oracle",
            Self::DuckDb => "DuckDB",
        }
    }

    pub fn default_port(&self) -> u16 {
        match self {
            Self::Sqlite | Self::DuckDb => 0,
            Self::Postgres => 5432,
            Self::Mysql | Self::MariaDb => 3306,
            Self::Redis => 6379,
            Self::MongoDb => 27017,
            Self::Mssql => 1433,
            Self::ClickHouse => 8123,
            Self::Oracle => 1521,
        }
    }

    pub fn default_uri_example(&self) -> &'static str {
        match self {
            Self::Sqlite => "./app.db",
            Self::Postgres => "postgresql://postgres:postgres@localhost:5432/postgres",
            Self::Mysql => "mysql://root:root@localhost:3306/app",
            Self::MariaDb => "mariadb://root:root@localhost:3306/app",
            Self::Redis => "redis://127.0.0.1:6379/0",
            Self::MongoDb => "mongodb://localhost:27017/admin",
            Self::Mssql => "mssql://sa:YourStrong!Passw0rd@localhost:1433/master",
            Self::ClickHouse => "clickhouse://default@localhost:8123/default",
            Self::Oracle => "oracle://system:oracle@localhost:1521/FREEPDB1",
            Self::DuckDb => "./analytics.duckdb",
        }
    }

    pub fn is_file_based(&self) -> bool {
        matches!(self, Self::Sqlite | Self::DuckDb)
    }

    pub fn is_nosql(&self) -> bool {
        matches!(self, Self::Redis | Self::MongoDb)
    }

    pub fn default_query(&self) -> &'static str {
        match self {
            Self::Sqlite => {
                "SELECT name, type FROM sqlite_master WHERE type IN ('table','view') AND name NOT LIKE 'sqlite_%' ORDER BY type, name;"
            }
            Self::Postgres => {
                "SELECT table_name, table_type FROM information_schema.tables WHERE table_schema = 'public' ORDER BY table_name LIMIT 200;"
            }
            Self::Mysql | Self::MariaDb => "SHOW FULL TABLES;",
            Self::Redis => "SCAN 0 COUNT 100",
            Self::MongoDb => "show collections",
            Self::Mssql => {
                "SELECT TABLE_NAME, TABLE_TYPE FROM INFORMATION_SCHEMA.TABLES ORDER BY TABLE_NAME;"
            }
            Self::ClickHouse => {
                "SELECT name, engine FROM system.tables WHERE database = currentDatabase() ORDER BY name LIMIT 200;"
            }
            Self::Oracle => {
                "SELECT table_name, 'TABLE' AS table_type FROM user_tables UNION ALL SELECT view_name, 'VIEW' FROM user_views ORDER BY 1"
            }
            Self::DuckDb => {
                "SELECT table_name, table_type FROM information_schema.tables WHERE table_schema = 'main' ORDER BY table_name;"
            }
        }
    }

    pub fn quote_ident(&self, ident: &str) -> String {
        match self {
            Self::Mysql | Self::MariaDb | Self::ClickHouse => {
                format!("`{}`", ident.replace('`', "``"))
            }
            Self::Mssql => format!("[{}]", ident.replace(']', "]]")),
            Self::Sqlite | Self::Postgres | Self::Oracle | Self::DuckDb => {
                format!("\"{}\"", ident.replace('"', "\"\""))
            }
            Self::Redis | Self::MongoDb => ident.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DbDiscoverySource {
    DockerContainer,
    PodmanContainer,
    LocalService,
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
            Self::DockerContainer => "Docker",
            Self::PodmanContainer => "Podman",
            Self::LocalService => "Local",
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
    pub container_runtime: Option<String>,
    pub runtime_running: Option<bool>,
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
            container_runtime: None,
            runtime_running: None,
            is_custom: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbObjectKind {
    Table,
    View,
    Collection,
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
    pub workspace_profiles: Vec<DbConnectionProfile>,
    pub runtime_profiles: Vec<DbConnectionProfile>,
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
    pub is_discovering: bool,
    pub runtime_discovered: bool,
    pub show_profile_switcher: bool,
    pub last_result: Option<DbQueryResult>,
    pub connection_status: Option<(bool, String)>,
    pub modal: Option<DbModalState>,

    sandbox_db_path: PathBuf,
    rx: Option<mpsc::Receiver<DbAsyncEvent>>,
    discovery_rx: Option<mpsc::Receiver<Vec<DbConnectionProfile>>>,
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
            workspace_profiles: Vec::new(),
            runtime_profiles: Vec::new(),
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
            is_discovering: false,
            runtime_discovered: false,
            show_profile_switcher: false,
            last_result: None,
            connection_status: None,
            modal: None,
            sandbox_db_path,
            rx: None,
            discovery_rx: None,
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
        let discovery = discover_project_databases(workspace_root);
        self.sql_files = discovery.sql_files;
        self.workspace_profiles = discovery.profiles;
        self.rebuild_merged_profiles();
    }

    pub fn discover_runtime_databases_async(
        &mut self,
        wakeup: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        if self.is_discovering {
            return;
        }
        self.is_discovering = true;
        self.runtime_discovered = true;
        let (tx, rx) = mpsc::channel();
        self.discovery_rx = Some(rx);
        thread::spawn(move || {
            let discovered = discover_runtime_databases();
            let _ = tx.send(discovered);
            if let Some(cb) = wakeup {
                cb();
            }
        });
    }

    pub fn rebuild_merged_profiles(&mut self) {
        let prev_active_id = self.active_profile().map(|p| p.id.clone());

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

        // 1. Custom user-saved connections first
        for cp in &self.custom_profiles {
            let mut p = cp.clone();
            p.is_custom = true;
            push_unique(&mut merged, &mut seen_keys, p);
        }

        // 2. Workspace-discovered databases (.db, .duckdb, .env, docker-compose, Prisma, configs)
        for p in &self.workspace_profiles {
            push_unique(&mut merged, &mut seen_keys, p.clone());
        }

        // 3. Live Docker / Podman containers & local database services
        for rp in &self.runtime_profiles {
            // If a LocalService matches an already-known localhost port for the same engine, skip duplicate
            if rp.source == DbDiscoverySource::LocalService {
                let rp_parsed = parse_db_uri(rp.kind, &rp.target);
                let already_port = merged.iter().any(|existing| {
                    existing.kind == rp.kind
                        && !existing.kind.is_file_based()
                        && {
                            let ep = parse_db_uri(existing.kind, &existing.target);
                            is_local_host(&ep.host) && ep.port == rp_parsed.port
                        }
                });
                if already_port {
                    continue;
                }
            }
            // If a live Docker/Podman container matches an existing compose/env profile on the same localhost port,
            // enrich that profile's docker_container + runtime_running state, or add the container directly if distinct.
            if matches!(
                rp.source,
                DbDiscoverySource::DockerContainer | DbDiscoverySource::PodmanContainer
            ) {
                let rp_parsed = parse_db_uri(rp.kind, &rp.target);
                if let Some(existing) = merged.iter_mut().find(|e| {
                    e.kind == rp.kind
                        && ((e.docker_container.is_some()
                            && e.docker_container == rp.docker_container)
                            || (rp_parsed.port > 0 && {
                                let ep = parse_db_uri(e.kind, &e.target);
                                is_local_host(&ep.host) && ep.port == rp_parsed.port
                            }))
                }) {
                    if existing.docker_container.is_none() {
                        existing.docker_container = rp.docker_container.clone();
                    }
                    if existing.container_runtime.is_none() {
                        existing.container_runtime = rp.container_runtime.clone();
                    }
                    existing.runtime_running = rp.runtime_running;
                    continue;
                }
            }
            push_unique(&mut merged, &mut seen_keys, rp.clone());
        }

        // 4. Always keep an interactive SQLite sandbox so the explorer works out of the box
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
                container_runtime: None,
                runtime_running: Some(true),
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
            container_runtime: None,
            runtime_running: Some(true),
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
            container_runtime: None,
            runtime_running: None,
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

    pub fn test_modal_connection(&mut self, wakeup: Option<Arc<dyn Fn() + Send + Sync>>) {
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        let target = modal.conn_target.as_str().trim().to_string();
        if target.is_empty() {
            modal.status_msg = "Connection target / URI cannot be empty.".to_string();
            modal.status_is_error = true;
            return;
        }
        let docker_raw = modal.conn_docker.as_str().trim().to_string();
        let profile = DbConnectionProfile {
            id: "__modal_test__".to_string(),
            name: modal.conn_name.as_str().trim().to_string(),
            kind: modal.conn_kind,
            target: if modal.conn_kind == DbEngineKind::Sqlite && target == ":memory:" {
                self.sandbox_db_path.to_string_lossy().to_string()
            } else {
                target
            },
            source: DbDiscoverySource::Custom,
            source_detail: "Connection test".to_string(),
            docker_container: if docker_raw.is_empty() {
                None
            } else {
                Some(docker_raw)
            },
            container_runtime: None,
            runtime_running: None,
            is_custom: true,
        };
        modal.status_msg = "Testing connection...".to_string();
        modal.status_is_error = false;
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
        let sql = match profile.kind {
            DbEngineKind::Redis => format!("DEL {}", quote_redis_arg(table)),
            DbEngineKind::MongoDb => format!(
                "{{\"drop\":{}}}",
                serde_json::to_string(table).unwrap_or_else(|_| format!("\"{table}\""))
            ),
            _ => format!("DROP TABLE {};", profile.kind.quote_ident(table)),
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
            DbEngineKind::Postgres
            | DbEngineKind::Mysql
            | DbEngineKind::MariaDb
            | DbEngineKind::Mssql
            | DbEngineKind::ClickHouse
            | DbEngineKind::Oracle
            | DbEngineKind::DuckDb => {
                format!("TRUNCATE TABLE {};", profile.kind.quote_ident(table))
            }
            DbEngineKind::Redis => format!("DEL {}", quote_redis_arg(table)),
            DbEngineKind::MongoDb => {
                format!(
                    "{{\"delete\":{},\"deletes\":[{{\"q\":{{}},\"limit\":0}}]}}",
                    serde_json::to_string(table).unwrap_or_else(|_| format!("\"{table}\""))
                )
            }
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
        let mut any = false;

        if let Some(drx) = &self.discovery_rx {
            if let Ok(found) = drx.try_recv() {
                self.is_discovering = false;
                self.discovery_rx = None;
                self.runtime_profiles = found;
                self.rebuild_merged_profiles();
                any = true;
            }
        }

        let Some(rx) = &self.rx else {
            return any;
        };
        let Ok(ev) = rx.try_recv() else {
            return any;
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
                            format!("{} object(s) ({}ms)", self.tables.len(), result.duration_ms),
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
                if profile_id == "__modal_test__" {
                    if let Some(m) = self.modal.as_mut() {
                        m.status_msg = message;
                        m.status_is_error = !ok;
                    }
                } else if active_id.as_deref() == Some(profile_id.as_str()) {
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
    matches!(ext.as_str(), "db" | "sqlite" | "sqlite3" | "db3" | "s3db")
}

pub fn is_duckdb_file_path(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(ext.as_str(), "duckdb" | "ddb")
}

// ============================================================================
// Live Runtime Discovery (Docker / Podman Containers & Local DB Services)
// ============================================================================

pub fn discover_runtime_databases() -> Vec<DbConnectionProfile> {
    let mut found = Vec::new();
    found.extend(discover_container_databases_with_cmd("docker"));
    found.extend(discover_container_databases_with_cmd("podman"));

    // Sort: running containers first, then by name
    found.sort_by(|a, b| {
        let ra = a.runtime_running.unwrap_or(false);
        let rb = b.runtime_running.unwrap_or(false);
        rb.cmp(&ra).then_with(|| a.name.cmp(&b.name))
    });

    // Probe local native listening ports not already covered by container discovery
    let claimed_ports: HashSet<(u8, u16)> = found
        .iter()
        .filter(|p| p.runtime_running.unwrap_or(false))
        .filter_map(|p| {
            let parsed = parse_db_uri(p.kind, &p.target);
            if parsed.port > 0 && is_local_host(&parsed.host) {
                Some((engine_key(p.kind), parsed.port))
            } else {
                None
            }
        })
        .collect();
    found.extend(discover_local_db_services(&claimed_ports));
    found
}

fn discover_container_databases_with_cmd(runtime_cmd: &str) -> Vec<DbConnectionProfile> {
    let mut ps_cmd = Command::new(runtime_cmd);
    ps_cmd
        .args(["ps", "-a", "--format", "{{.ID}}"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        ps_cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(ps_out) = ps_cmd.output() else {
        return Vec::new();
    };
    if !ps_out.status.success() {
        return Vec::new();
    }
    let ids: Vec<String> = String::from_utf8_lossy(&ps_out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if ids.is_empty() {
        return Vec::new();
    }

    let mut insp_cmd = Command::new(runtime_cmd);
    insp_cmd.arg("inspect");
    for id in &ids {
        insp_cmd.arg(id);
    }
    insp_cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        insp_cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(insp_out) = insp_cmd.output() else {
        return Vec::new();
    };
    if !insp_out.status.success() {
        return Vec::new();
    }
    let raw_json = String::from_utf8_lossy(&insp_out.stdout);
    parse_docker_inspect_json(&raw_json, runtime_cmd)
}

pub fn parse_docker_inspect_json(raw_json: &str, runtime_cmd: &str) -> Vec<DbConnectionProfile> {
    let Ok(serde_json::Value::Array(containers)) = serde_json::from_str::<serde_json::Value>(raw_json)
    else {
        return Vec::new();
    };
    let source = if runtime_cmd.eq_ignore_ascii_case("podman") {
        DbDiscoverySource::PodmanContainer
    } else {
        DbDiscoverySource::DockerContainer
    };

    let mut out = Vec::new();
    for item in containers {
        let cname = item
            .get("Name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim_start_matches('/')
            .trim()
            .to_string();
        if cname.is_empty() {
            continue;
        }
        let image = item
            .get("Config")
            .and_then(|c| c.get("Image"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let running = item
            .get("State")
            .and_then(|s| s.get("Running"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let state_status = item
            .get("State")
            .and_then(|s| s.get("Status"))
            .and_then(|v| v.as_str())
            .unwrap_or(if running { "running" } else { "exited" });

        // Collect Config.Env into map
        let mut env: HashMap<String, String> = HashMap::new();
        if let Some(arr) = item
            .get("Config")
            .and_then(|c| c.get("Env"))
            .and_then(|e| e.as_array())
        {
            for entry in arr {
                if let Some(s) = entry.as_str() {
                    if let Some((k, v)) = s.split_once('=') {
                        env.insert(k.to_string(), v.to_string());
                    }
                }
            }
        }

        // Collect Config.Cmd
        let cmd_args: Vec<String> = item
            .get("Config")
            .and_then(|c| c.get("Cmd"))
            .and_then(|c| c.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        // Collect port mappings: container_port -> first host_port
        let mut mapped_ports: HashMap<u16, u16> = HashMap::new();
        let mut exposed_ports: HashSet<u16> = HashSet::new();
        if let Some(ports_obj) = item
            .get("NetworkSettings")
            .and_then(|n| n.get("Ports"))
            .and_then(|p| p.as_object())
        {
            for (k, v) in ports_obj {
                if let Some(cport) = k.split('/').next().and_then(|s| s.parse::<u16>().ok()) {
                    exposed_ports.insert(cport);
                    if let Some(arr) = v.as_array() {
                        if let Some(hp) = arr
                            .first()
                            .and_then(|b| b.get("HostPort"))
                            .and_then(|p| p.as_str())
                            .and_then(|s| s.parse::<u16>().ok())
                        {
                            mapped_ports.insert(cport, hp);
                        }
                    }
                }
            }
        }
        if let Some(exp_obj) = item
            .get("Config")
            .and_then(|c| c.get("ExposedPorts"))
            .and_then(|p| p.as_object())
        {
            for k in exp_obj.keys() {
                if let Some(cport) = k.split('/').next().and_then(|s| s.parse::<u16>().ok()) {
                    exposed_ports.insert(cport);
                }
            }
        }

        let Some(kind) = classify_docker_container(&image, &cname, &env, &exposed_ports) else {
            continue;
        };

        let container_port = match kind {
            DbEngineKind::ClickHouse => {
                if mapped_ports.contains_key(&8123) || exposed_ports.contains(&8123) {
                    8123
                } else {
                    9000
                }
            }
            _ => kind.default_port(),
        };
        let host_port = mapped_ports.get(&container_port).copied();
        let port_str = host_port
            .map(|p| p.to_string())
            .unwrap_or_else(|| "0".to_string());

        let (uri, port_badge) = match kind {
            DbEngineKind::Postgres => {
                let user = env
                    .get("POSTGRES_USER")
                    .or_else(|| env.get("PGUSER"))
                    .cloned()
                    .unwrap_or_else(|| "postgres".to_string());
                let pass = env
                    .get("POSTGRES_PASSWORD")
                    .or_else(|| env.get("PGPASSWORD"))
                    .cloned()
                    .unwrap_or_default();
                let db = env
                    .get("POSTGRES_DB")
                    .or_else(|| env.get("PGDATABASE"))
                    .cloned()
                    .unwrap_or_else(|| user.clone());
                let u = if host_port.is_some() {
                    format_uri("postgresql", &user, &pass, "127.0.0.1", &port_str, &db)
                } else {
                    format_uri("postgresql", &user, &pass, &cname, "0", &db)
                };
                (u, host_port.map(|p| format!(":{p}")).unwrap_or_else(|| "exec".to_string()))
            }
            DbEngineKind::MariaDb | DbEngineKind::Mysql => {
                let scheme = if kind == DbEngineKind::MariaDb {
                    "mariadb"
                } else {
                    "mysql"
                };
                let user = env
                    .get("MARIADB_USER")
                    .or_else(|| env.get("MYSQL_USER"))
                    .cloned()
                    .unwrap_or_else(|| "root".to_string());
                let pass = env
                    .get("MARIADB_PASSWORD")
                    .or_else(|| env.get("MYSQL_PASSWORD"))
                    .or_else(|| env.get("MARIADB_ROOT_PASSWORD"))
                    .or_else(|| env.get("MYSQL_ROOT_PASSWORD"))
                    .cloned()
                    .unwrap_or_default();
                let db = env
                    .get("MARIADB_DATABASE")
                    .or_else(|| env.get("MYSQL_DATABASE"))
                    .cloned()
                    .unwrap_or_default();
                let u = if host_port.is_some() {
                    format_uri(scheme, &user, &pass, "127.0.0.1", &port_str, &db)
                } else {
                    format_uri(scheme, &user, &pass, &cname, "0", &db)
                };
                (u, host_port.map(|p| format!(":{p}")).unwrap_or_else(|| "exec".to_string()))
            }
            DbEngineKind::Redis => {
                let mut pass = env
                    .get("REDIS_PASSWORD")
                    .or_else(|| env.get("VALKEY_PASSWORD"))
                    .cloned()
                    .unwrap_or_default();
                if pass.is_empty() {
                    for w in cmd_args.windows(2) {
                        if w[0] == "--requirepass" {
                            pass = w[1].clone();
                            break;
                        }
                    }
                }
                let u = if host_port.is_some() {
                    format_uri("redis", "", &pass, "127.0.0.1", &port_str, "0")
                } else {
                    format_uri("redis", "", &pass, &cname, "0", "0")
                };
                (u, host_port.map(|p| format!(":{p}")).unwrap_or_else(|| "exec".to_string()))
            }
            DbEngineKind::MongoDb => {
                let user = env
                    .get("MONGO_INITDB_ROOT_USERNAME")
                    .cloned()
                    .unwrap_or_default();
                let pass = env
                    .get("MONGO_INITDB_ROOT_PASSWORD")
                    .cloned()
                    .unwrap_or_default();
                let db = env
                    .get("MONGO_INITDB_DATABASE")
                    .cloned()
                    .unwrap_or_else(|| "admin".to_string());
                let u = if host_port.is_some() {
                    format_uri("mongodb", &user, &pass, "127.0.0.1", &port_str, &db)
                } else {
                    format_uri("mongodb", &user, &pass, &cname, "0", &db)
                };
                (u, host_port.map(|p| format!(":{p}")).unwrap_or_else(|| "exec".to_string()))
            }
            DbEngineKind::Mssql => {
                let pass = env
                    .get("MSSQL_SA_PASSWORD")
                    .or_else(|| env.get("SA_PASSWORD"))
                    .cloned()
                    .unwrap_or_default();
                let db = env
                    .get("MSSQL_DB")
                    .cloned()
                    .unwrap_or_else(|| "master".to_string());
                let u = if host_port.is_some() {
                    format_uri("mssql", "sa", &pass, "127.0.0.1", &port_str, &db)
                } else {
                    format_uri("mssql", "sa", &pass, &cname, "0", &db)
                };
                (u, host_port.map(|p| format!(":{p}")).unwrap_or_else(|| "exec".to_string()))
            }
            DbEngineKind::ClickHouse => {
                let user = env
                    .get("CLICKHOUSE_USER")
                    .cloned()
                    .unwrap_or_else(|| "default".to_string());
                let pass = env.get("CLICKHOUSE_PASSWORD").cloned().unwrap_or_default();
                let db = env
                    .get("CLICKHOUSE_DB")
                    .cloned()
                    .unwrap_or_else(|| "default".to_string());
                let u = if host_port.is_some() {
                    format_uri("clickhouse", &user, &pass, "127.0.0.1", &port_str, &db)
                } else {
                    format_uri("clickhouse", &user, &pass, &cname, "0", &db)
                };
                (u, host_port.map(|p| format!(":{p}")).unwrap_or_else(|| "exec".to_string()))
            }
            DbEngineKind::Oracle => {
                let user = env
                    .get("APP_USER")
                    .cloned()
                    .unwrap_or_else(|| "system".to_string());
                let pass = env
                    .get("ORACLE_PASSWORD")
                    .or_else(|| env.get("ORACLE_PWD"))
                    .or_else(|| env.get("APP_USER_PASSWORD"))
                    .cloned()
                    .unwrap_or_default();
                let db = env
                    .get("ORACLE_DATABASE")
                    .or_else(|| env.get("ORACLE_PDB"))
                    .cloned()
                    .unwrap_or_else(|| "FREEPDB1".to_string());
                let u = if host_port.is_some() {
                    format_uri("oracle", &user, &pass, "127.0.0.1", &port_str, &db)
                } else {
                    format_uri("oracle", &user, &pass, &cname, "0", &db)
                };
                (u, host_port.map(|p| format!(":{p}")).unwrap_or_else(|| "exec".to_string()))
            }
            DbEngineKind::Sqlite | DbEngineKind::DuckDb => continue,
        };

        let status_tag = if running {
            format!("Up · {port_badge}")
        } else {
            state_status.to_string()
        };
        out.push(DbConnectionProfile {
            id: format!("{runtime_cmd}:{cname}:{uri}"),
            name: format!("{cname} ({port_badge})"),
            kind,
            target: uri,
            source,
            source_detail: format!("{image} · {status_tag}"),
            docker_container: Some(cname),
            container_runtime: Some(runtime_cmd.to_string()),
            runtime_running: Some(running),
            is_custom: false,
        });
    }
    out
}

fn classify_docker_container(
    image: &str,
    container_name: &str,
    env: &HashMap<String, String>,
    exposed_ports: &HashSet<u16>,
) -> Option<DbEngineKind> {
    let img = image.to_ascii_lowercase();
    let cname = container_name.to_ascii_lowercase();

    // Exclude obvious tunnel/proxy/UI containers even if name contains db
    if img.contains("pgadmin")
        || img.contains("phpmyadmin")
        || img.contains("adminer")
        || img.contains("mongo-express")
        || img.contains("redis-commander")
        || img.contains("redisinsight")
        || img.contains("db-tunnel")
    {
        return None;
    }

    // Signal 1: Image name
    if img.contains("postgres")
        || img.contains("postgis")
        || img.contains("timescale")
        || img.contains("pgvector")
        || img.contains("cockroach")
        || img.contains("citus")
        || img.contains("paradedb")
    {
        return Some(DbEngineKind::Postgres);
    }
    if img.contains("mariadb") {
        return Some(DbEngineKind::MariaDb);
    }
    if img.contains("mysql")
        || img.contains("percona")
        || img.contains("tidb")
        || img.contains("oceanbase")
    {
        return Some(DbEngineKind::Mysql);
    }
    if img.contains("redis")
        || img.contains("valkey")
        || img.contains("keydb")
        || img.contains("dragonfly")
        || img.contains("kvrocks")
    {
        return Some(DbEngineKind::Redis);
    }
    if img.contains("mongo") || img.contains("ferretdb") {
        return Some(DbEngineKind::MongoDb);
    }
    if img.contains("mssql") || img.contains("sqlserver") || img.contains("azure-sql-edge") {
        return Some(DbEngineKind::Mssql);
    }
    if img.contains("clickhouse") {
        return Some(DbEngineKind::ClickHouse);
    }
    if img.contains("oracle") && !img.contains("oraclelinux") {
        return Some(DbEngineKind::Oracle);
    }

    // Signal 2 & 3: Custom/private-registry DB images (avoid false positives on web/API app containers
    // that receive DB client credentials via env vars like `MYSQL_DATABASE` + `MYSQL_HOST`)
    let looks_like_app = img.contains("node")
        || img.contains("python")
        || img.contains("nginx")
        || img.contains("caddy")
        || img.contains("traefik")
        || img.contains("api")
        || img.contains("backend")
        || img.contains("frontend")
        || img.contains("worker")
        || img.contains("web")
        || img.contains("gateway")
        || cname.contains("-api")
        || cname.contains("_api")
        || cname.contains("backend")
        || cname.contains("frontend");
    if looks_like_app {
        return None;
    }

    let has_client_host_var = env.contains_key("MYSQL_HOST")
        || env.contains_key("POSTGRES_HOST")
        || env.contains_key("PGHOST")
        || env.contains_key("DB_HOST")
        || env.contains_key("DATABASE_URL")
        || env.contains_key("REDIS_HOST")
        || env.contains_key("MONGO_HOST")
        || env.contains_key("MONGODB_URI");

    if !has_client_host_var {
        if (env.contains_key("POSTGRES_PASSWORD")
            || env.contains_key("POSTGRES_DB")
            || env.contains_key("POSTGRES_USER"))
            && (exposed_ports.is_empty() || exposed_ports.contains(&5432))
        {
            return Some(DbEngineKind::Postgres);
        }
        if (env.contains_key("MARIADB_ROOT_PASSWORD")
            || env.contains_key("MARIADB_DATABASE")
            || env.contains_key("MARIADB_PASSWORD"))
            && (exposed_ports.is_empty() || exposed_ports.contains(&3306))
        {
            return Some(DbEngineKind::MariaDb);
        }
        if (env.contains_key("MYSQL_ROOT_PASSWORD")
            || env.contains_key("MYSQL_DATABASE")
            || env.contains_key("MYSQL_PASSWORD"))
            && (exposed_ports.is_empty() || exposed_ports.contains(&3306))
        {
            return Some(DbEngineKind::Mysql);
        }
        if (env.contains_key("MONGO_INITDB_ROOT_USERNAME")
            || env.contains_key("MONGO_INITDB_DATABASE"))
            && (exposed_ports.is_empty() || exposed_ports.contains(&27017))
        {
            return Some(DbEngineKind::MongoDb);
        }
        if (env.contains_key("MSSQL_SA_PASSWORD") || env.contains_key("SA_PASSWORD"))
            && (exposed_ports.is_empty() || exposed_ports.contains(&1433))
        {
            return Some(DbEngineKind::Mssql);
        }
        if (env.contains_key("CLICKHOUSE_DB") || env.contains_key("CLICKHOUSE_USER"))
            && (exposed_ports.is_empty()
                || exposed_ports.contains(&8123)
                || exposed_ports.contains(&9000))
        {
            return Some(DbEngineKind::ClickHouse);
        }
        if (env.contains_key("ORACLE_PASSWORD") || env.contains_key("ORACLE_PWD"))
            && (exposed_ports.is_empty() || exposed_ports.contains(&1521))
        {
            return Some(DbEngineKind::Oracle);
        }
    }

    // Signal 3: Well-known DB exposed ports
    if exposed_ports.contains(&5432) {
        return Some(DbEngineKind::Postgres);
    }
    if exposed_ports.contains(&3306) {
        return Some(if cname.contains("maria") {
            DbEngineKind::MariaDb
        } else {
            DbEngineKind::Mysql
        });
    }
    if exposed_ports.contains(&6379) {
        return Some(DbEngineKind::Redis);
    }
    if exposed_ports.contains(&27017) {
        return Some(DbEngineKind::MongoDb);
    }
    if exposed_ports.contains(&1433) {
        return Some(DbEngineKind::Mssql);
    }
    if exposed_ports.contains(&8123) {
        return Some(DbEngineKind::ClickHouse);
    }
    if exposed_ports.contains(&1521) {
        return Some(DbEngineKind::Oracle);
    }
    None
}

fn is_local_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    h == "localhost" || h == "127.0.0.1" || h == "::1" || h == "0.0.0.0"
}

fn discover_local_db_services(claimed_ports: &HashSet<(u8, u16)>) -> Vec<DbConnectionProfile> {
    let candidates: &[(DbEngineKind, u16, &str)] = &[
        (DbEngineKind::Postgres, 5432, "postgresql://postgres@127.0.0.1:5432/postgres"),
        (DbEngineKind::Mysql, 3306, "mysql://root@127.0.0.1:3306"),
        (DbEngineKind::Redis, 6379, "redis://127.0.0.1:6379/0"),
        (DbEngineKind::MongoDb, 27017, "mongodb://127.0.0.1:27017/admin"),
        (DbEngineKind::Mssql, 1433, "mssql://sa@127.0.0.1:1433/master"),
        (DbEngineKind::ClickHouse, 8123, "clickhouse://default@127.0.0.1:8123/default"),
        (DbEngineKind::Oracle, 1521, "oracle://system@127.0.0.1:1521/FREEPDB1"),
    ];
    let mut handles = Vec::new();
    for &(kind, port, default_uri) in candidates {
        if claimed_ports.contains(&(engine_key(kind), port)) {
            continue;
        }
        if kind == DbEngineKind::Mysql
            && claimed_ports.contains(&(engine_key(DbEngineKind::MariaDb), port))
        {
            continue;
        }
        handles.push(thread::spawn(move || {
            let addr: SocketAddr = ([127, 0, 0, 1], port).into();
            if TcpStream::connect_timeout(&addr, Duration::from_millis(90)).is_err() {
                return None;
            }
            let mut detected_kind = kind;
            let mut uri = default_uri.to_string();
            let mut detail = format!("127.0.0.1:{port} (listening)");
            if kind == DbEngineKind::Mysql {
                if let Some(banner) = crate::db_protocols::probe_mysql_greeting_banner("127.0.0.1", port) {
                    if banner.to_ascii_lowercase().contains("mariadb") {
                        detected_kind = DbEngineKind::MariaDb;
                        uri = format!("mariadb://root@127.0.0.1:{port}");
                    }
                    detail = format!("127.0.0.1:{port} · {banner}");
                }
            }
            Some(DbConnectionProfile {
                id: format!("local:{}:{port}", engine_key(detected_kind)),
                name: format!("Local {} (:{port})", detected_kind.short_badge()),
                kind: detected_kind,
                target: uri,
                source: DbDiscoverySource::LocalService,
                source_detail: detail,
                docker_container: None,
                container_runtime: None,
                runtime_running: Some(true),
                is_custom: false,
            })
        }));
    }
    let mut out = Vec::new();
    for h in handles {
        if let Ok(Some(p)) = h.join() {
            out.push(p);
        }
    }
    out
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

            // 1. SQLite & DuckDB files
            if is_sqlite_file_path(&p) {
                out.profiles.push(DbConnectionProfile {
                    id: format!("sqlite:{}", p.display()),
                    name: fname.to_string(),
                    kind: DbEngineKind::Sqlite,
                    target: p.to_string_lossy().to_string(),
                    source: DbDiscoverySource::WorkspaceFile,
                    source_detail: rel,
                    ..Default::default()
                });
                continue;
            }
            if is_duckdb_file_path(&p) {
                out.profiles.push(DbConnectionProfile {
                    id: format!("duckdb:{}", p.display()),
                    name: fname.to_string(),
                    kind: DbEngineKind::DuckDb,
                    target: p.to_string_lossy().to_string(),
                    source: DbDiscoverySource::WorkspaceFile,
                    source_detail: rel,
                    ..Default::default()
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
            || uk.contains("MARIADB")
            || uk.contains("REDIS")
            || uk.contains("VALKEY")
            || uk.contains("MONGO")
            || uk.contains("MSSQL")
            || uk.contains("SQLSERVER")
            || uk.contains("CLICKHOUSE")
            || uk.contains("ORACLE")
            || uk.contains("DUCKDB")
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
                ..Default::default()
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
                ..Default::default()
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
                ..Default::default()
            });
        } else if drv.contains("mariadb") {
            let p = port.unwrap_or_else(|| "3306".to_string());
            let uri = format_uri("mariadb", &user, &pass, &host, &p, &db);
            out.push(DbConnectionProfile {
                id: format!("env-composite:{rel}:mariadb:{uri}"),
                name: format!("MariaDB {} ({file_label})", if db.is_empty() { &host } else { &db }),
                kind: DbEngineKind::MariaDb,
                target: uri,
                source: DbDiscoverySource::EnvFile,
                source_detail: format!("{rel}: DB_HOST={host}"),
                ..Default::default()
            });
        } else if drv.contains("mysql") {
            let p = port.unwrap_or_else(|| "3306".to_string());
            let uri = format_uri("mysql", &user, &pass, &host, &p, &db);
            out.push(DbConnectionProfile {
                id: format!("env-composite:{rel}:mysql:{uri}"),
                name: format!("MySQL {} ({file_label})", if db.is_empty() { &host } else { &db }),
                kind: DbEngineKind::Mysql,
                target: uri,
                source: DbDiscoverySource::EnvFile,
                source_detail: format!("{rel}: DB_HOST={host}"),
                ..Default::default()
            });
        } else if drv.contains("mongo") {
            let p = port.unwrap_or_else(|| "27017".to_string());
            let uri = format_uri("mongodb", &user, &pass, &host, &p, &db);
            out.push(DbConnectionProfile {
                id: format!("env-composite:{rel}:mongo:{uri}"),
                name: format!("Mongo {} ({file_label})", if db.is_empty() { &host } else { &db }),
                kind: DbEngineKind::MongoDb,
                target: uri,
                source: DbDiscoverySource::EnvFile,
                source_detail: format!("{rel}: DB_HOST={host}"),
                ..Default::default()
            });
        } else if drv.contains("mssql") || drv.contains("sqlsrv") || drv.contains("sqlserver") {
            let p = port.unwrap_or_else(|| "1433".to_string());
            let uri = format_uri("mssql", &user, &pass, &host, &p, &db);
            out.push(DbConnectionProfile {
                id: format!("env-composite:{rel}:mssql:{uri}"),
                name: format!("MSSQL {} ({file_label})", if db.is_empty() { &host } else { &db }),
                kind: DbEngineKind::Mssql,
                target: uri,
                source: DbDiscoverySource::EnvFile,
                source_detail: format!("{rel}: DB_HOST={host}"),
                ..Default::default()
            });
        } else if drv.contains("clickhouse") {
            let p = port.unwrap_or_else(|| "8123".to_string());
            let uri = format_uri("clickhouse", &user, &pass, &host, &p, &db);
            out.push(DbConnectionProfile {
                id: format!("env-composite:{rel}:ch:{uri}"),
                name: format!("CH {} ({file_label})", if db.is_empty() { &host } else { &db }),
                kind: DbEngineKind::ClickHouse,
                target: uri,
                source: DbDiscoverySource::EnvFile,
                source_detail: format!("{rel}: DB_HOST={host}"),
                ..Default::default()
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
                ..Default::default()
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
        if img.contains("postgres")
            || img.contains("postgis")
            || img.contains("timescale")
            || img.contains("pgvector")
            || img.contains("cockroach")
        {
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
                ..Default::default()
            });
        } else if img.contains("mariadb") {
            let port = svc.host_port.unwrap_or_else(|| "3306".to_string());
            let user = svc
                .env
                .get("MARIADB_USER")
                .or_else(|| svc.env.get("MYSQL_USER"))
                .cloned()
                .unwrap_or_else(|| "root".to_string());
            let pass = svc
                .env
                .get("MARIADB_PASSWORD")
                .or_else(|| svc.env.get("MARIADB_ROOT_PASSWORD"))
                .or_else(|| svc.env.get("MYSQL_PASSWORD"))
                .or_else(|| svc.env.get("MYSQL_ROOT_PASSWORD"))
                .cloned()
                .unwrap_or_default();
            let db = svc
                .env
                .get("MARIADB_DATABASE")
                .or_else(|| svc.env.get("MYSQL_DATABASE"))
                .cloned()
                .unwrap_or_default();
            let uri = format_uri("mariadb", &user, &pass, "localhost", &port, &db);
            out.push(DbConnectionProfile {
                id: format!("compose:{rel}:{}:{}", svc.name, uri),
                name: format!("MariaDB {} (:{port})", svc.name),
                kind: DbEngineKind::MariaDb,
                target: uri,
                source: DbDiscoverySource::DockerCompose,
                source_detail: format!("{rel} · {}", svc.name),
                docker_container: cname,
                ..Default::default()
            });
        } else if img.contains("mysql") || img.contains("percona") || img.contains("tidb") {
            let port = svc.host_port.unwrap_or_else(|| "3306".to_string());
            let user = svc
                .env
                .get("MYSQL_USER")
                .cloned()
                .unwrap_or_else(|| "root".to_string());
            let pass = svc
                .env
                .get("MYSQL_PASSWORD")
                .or_else(|| svc.env.get("MYSQL_ROOT_PASSWORD"))
                .cloned()
                .unwrap_or_default();
            let db = svc
                .env
                .get("MYSQL_DATABASE")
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
                ..Default::default()
            });
        } else if img.contains("redis")
            || img.contains("valkey")
            || img.contains("dragonfly")
            || img.contains("keydb")
        {
            let port = svc.host_port.unwrap_or_else(|| "6379".to_string());
            let pass = svc
                .env
                .get("REDIS_PASSWORD")
                .or_else(|| svc.env.get("VALKEY_PASSWORD"))
                .cloned()
                .unwrap_or_default();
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
                ..Default::default()
            });
        } else if img.contains("mongo") && !img.contains("mongo-express") {
            let port = svc.host_port.unwrap_or_else(|| "27017".to_string());
            let user = svc
                .env
                .get("MONGO_INITDB_ROOT_USERNAME")
                .cloned()
                .unwrap_or_default();
            let pass = svc
                .env
                .get("MONGO_INITDB_ROOT_PASSWORD")
                .cloned()
                .unwrap_or_default();
            let db = svc
                .env
                .get("MONGO_INITDB_DATABASE")
                .cloned()
                .unwrap_or_else(|| "admin".to_string());
            let uri = format_uri("mongodb", &user, &pass, "localhost", &port, &db);
            out.push(DbConnectionProfile {
                id: format!("compose:{rel}:{}:{}", svc.name, uri),
                name: format!("Mongo {} (:{port})", svc.name),
                kind: DbEngineKind::MongoDb,
                target: uri,
                source: DbDiscoverySource::DockerCompose,
                source_detail: format!("{rel} · {}", svc.name),
                docker_container: cname,
                ..Default::default()
            });
        } else if img.contains("mssql") || img.contains("sqlserver") || img.contains("azure-sql-edge") {
            let port = svc.host_port.unwrap_or_else(|| "1433".to_string());
            let pass = svc
                .env
                .get("MSSQL_SA_PASSWORD")
                .or_else(|| svc.env.get("SA_PASSWORD"))
                .cloned()
                .unwrap_or_default();
            let uri = format_uri("mssql", "sa", &pass, "localhost", &port, "master");
            out.push(DbConnectionProfile {
                id: format!("compose:{rel}:{}:{}", svc.name, uri),
                name: format!("MSSQL {} (:{port})", svc.name),
                kind: DbEngineKind::Mssql,
                target: uri,
                source: DbDiscoverySource::DockerCompose,
                source_detail: format!("{rel} · {}", svc.name),
                docker_container: cname,
                ..Default::default()
            });
        } else if img.contains("clickhouse") {
            let port = svc.host_port.unwrap_or_else(|| "8123".to_string());
            let user = svc
                .env
                .get("CLICKHOUSE_USER")
                .cloned()
                .unwrap_or_else(|| "default".to_string());
            let pass = svc.env.get("CLICKHOUSE_PASSWORD").cloned().unwrap_or_default();
            let db = svc
                .env
                .get("CLICKHOUSE_DB")
                .cloned()
                .unwrap_or_else(|| "default".to_string());
            let uri = format_uri("clickhouse", &user, &pass, "localhost", &port, &db);
            out.push(DbConnectionProfile {
                id: format!("compose:{rel}:{}:{}", svc.name, uri),
                name: format!("CH {} (:{port})", svc.name),
                kind: DbEngineKind::ClickHouse,
                target: uri,
                source: DbDiscoverySource::DockerCompose,
                source_detail: format!("{rel} · {}", svc.name),
                docker_container: cname,
                ..Default::default()
            });
        } else if img.contains("oracle") && !img.contains("oraclelinux") {
            let port = svc.host_port.unwrap_or_else(|| "1521".to_string());
            let pass = svc
                .env
                .get("ORACLE_PASSWORD")
                .or_else(|| svc.env.get("ORACLE_PWD"))
                .cloned()
                .unwrap_or_default();
            let db = svc
                .env
                .get("ORACLE_DATABASE")
                .cloned()
                .unwrap_or_else(|| "FREEPDB1".to_string());
            let uri = format_uri("oracle", "system", &pass, "localhost", &port, &db);
            out.push(DbConnectionProfile {
                id: format!("compose:{rel}:{}:{}", svc.name, uri),
                name: format!("Oracle {} (:{port})", svc.name),
                kind: DbEngineKind::Oracle,
                target: uri,
                source: DbDiscoverySource::DockerCompose,
                source_detail: format!("{rel} · {}", svc.name),
                docker_container: cname,
                ..Default::default()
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
            ..Default::default()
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
        // Detect ASP.NET / ADO.NET connection strings like `Server=localhost,1433;Database=app;User Id=sa;Password=pw;`
        let lower_line = trimmed.to_ascii_lowercase();
        if (lower_line.contains("server=") || lower_line.contains("data source="))
            && (lower_line.contains("database=") || lower_line.contains("initial catalog="))
        {
            if let Some(uri) = parse_ado_net_mssql_string(trimmed) {
                out.push(DbConnectionProfile {
                    id: format!("cfg:{rel}:{uri}"),
                    name: format!("SQL Server ({fname})"),
                    kind: DbEngineKind::Mssql,
                    target: uri,
                    source: DbDiscoverySource::ConfigFile,
                    source_detail: rel.clone(),
                    ..Default::default()
                });
            }
        }
        // Scan for standard and JDBC URIs across all supported engines
        for token in trimmed.split(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',' || c == ';') {
            let t_lower = token.to_ascii_lowercase();
            if t_lower.starts_with("jdbc:")
                || t_lower.starts_with("postgresql://")
                || t_lower.starts_with("postgres://")
                || t_lower.starts_with("mysql://")
                || t_lower.starts_with("mariadb://")
                || t_lower.starts_with("redis://")
                || t_lower.starts_with("rediss://")
                || t_lower.starts_with("mongodb://")
                || t_lower.starts_with("mongodb+srv://")
                || t_lower.starts_with("mssql://")
                || t_lower.starts_with("sqlserver://")
                || t_lower.starts_with("clickhouse://")
                || t_lower.starts_with("oracle://")
                || t_lower.starts_with("duckdb:")
                || t_lower.starts_with("sqlite:")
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
                        ..Default::default()
                    });
                }
            }
        }
    }
}

fn parse_ado_net_mssql_string(line: &str) -> Option<String> {
    // Extract quoted value containing `Server=` / `Data Source=` (handles single-line or multi-line JSON)
    let candidate = line
        .split('"')
        .find(|seg| {
            let l = seg.to_ascii_lowercase();
            (l.contains("server=") || l.contains("data source="))
                && (l.contains("database=") || l.contains("initial catalog="))
        })
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            if let Some((_, rhs)) = line.rsplit_once(':') {
                strip_quotes(rhs.trim().trim_end_matches([',', '}']))
            } else {
                strip_quotes(line)
            }
        });
    let mut host = String::new();
    let mut port = "1433".to_string();
    let mut db = String::new();
    let mut user = String::new();
    let mut pass = String::new();
    for part in candidate.split(';') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let kl = k.trim().to_ascii_lowercase();
        let val = v.trim();
        match kl.as_str() {
            "server" | "data source" => {
                if let Some((h, p)) = val.split_once(',') {
                    host = h.trim().to_string();
                    if !p.trim().is_empty() {
                        port = p.trim().to_string();
                    }
                } else {
                    host = val.to_string();
                }
            }
            "database" | "initial catalog" => db = val.to_string(),
            "user id" | "uid" | "user" => user = val.to_string(),
            "password" | "pwd" => pass = val.to_string(),
            _ => {}
        }
    }
    if host.is_empty() {
        return None;
    }
    Some(format_uri("mssql", &user, &pass, &host, &port, &db))
}

fn classify_connection_uri(
    workspace_root: &Path,
    base_dir: Option<&Path>,
    raw: &str,
) -> Option<(DbEngineKind, String)> {
    let val = raw.trim().strip_prefix("jdbc:").unwrap_or(raw.trim());
    if val.is_empty() {
        return None;
    }
    let lower = val.to_ascii_lowercase();
    if lower.starts_with("postgres://") || lower.starts_with("postgresql://") {
        return Some((DbEngineKind::Postgres, val.to_string()));
    }
    if lower.starts_with("mariadb://") {
        return Some((DbEngineKind::MariaDb, val.to_string()));
    }
    if lower.starts_with("mysql://") {
        return Some((DbEngineKind::Mysql, val.to_string()));
    }
    if lower.starts_with("redis://") || lower.starts_with("rediss://") {
        return Some((DbEngineKind::Redis, val.to_string()));
    }
    if lower.starts_with("mongodb://") || lower.starts_with("mongodb+srv://") {
        return Some((DbEngineKind::MongoDb, val.to_string()));
    }
    if lower.starts_with("mssql://") || lower.starts_with("sqlserver://") {
        return Some((DbEngineKind::Mssql, val.to_string()));
    }
    if lower.starts_with("clickhouse://") {
        return Some((DbEngineKind::ClickHouse, val.to_string()));
    }
    if lower.starts_with("oracle://") {
        return Some((DbEngineKind::Oracle, val.to_string()));
    }
    if let Some(rest) = lower
        .strip_prefix("oracle:thin:@//")
        .or_else(|| lower.strip_prefix("oracle:thin:@"))
    {
        let orig_rest = &val[val.len() - rest.len()..];
        return Some((DbEngineKind::Oracle, format!("oracle://{orig_rest}")));
    }
    if let Some(rest) = val
        .strip_prefix("duckdb:///")
        .or_else(|| val.strip_prefix("duckdb://"))
        .or_else(|| val.strip_prefix("duckdb:"))
    {
        let path_part = rest.split('?').next().unwrap_or(rest);
        let resolved = resolve_sqlite_path(workspace_root, base_dir, path_part);
        return Some((DbEngineKind::DuckDb, resolved));
    }
    if lower.ends_with(".duckdb") || lower.ends_with(".ddb") {
        let resolved = resolve_sqlite_path(workspace_root, base_dir, val);
        return Some((DbEngineKind::DuckDb, resolved));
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
    if kind.is_file_based() {
        return Path::new(target)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(kind.label())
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
        DbEngineKind::MariaDb => 4,
        DbEngineKind::Redis => 5,
        DbEngineKind::MongoDb => 6,
        DbEngineKind::Mssql => 7,
        DbEngineKind::ClickHouse => 8,
        DbEngineKind::Oracle => 9,
        DbEngineKind::DuckDb => 10,
    }
}

fn normalize_target_key(kind: DbEngineKind, target: &str) -> String {
    if kind.is_file_based() {
        let s = target.replace('\\', "/");
        #[cfg(target_os = "windows")]
        return s.to_ascii_lowercase();
        #[cfg(not(target_os = "windows"))]
        return s;
    }
    target.trim().to_string()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex_str, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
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
    let trimmed = target.trim().strip_prefix("jdbc:").unwrap_or(target.trim());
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
            Some((u, p)) => (percent_decode(u), percent_decode(p)),
            None => (percent_decode(up), String::new()),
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
    if kind == DbEngineKind::MongoDb {
        let mut cmd = serde_json::Map::new();
        cmd.insert("find".to_string(), serde_json::Value::String(table.to_string()));
        let trimmed = where_filter.trim();
        if !trimmed.is_empty() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
                if v.is_object() {
                    cmd.insert("filter".to_string(), v);
                }
            } else if let Some(cols) = columns.filter(|c| !c.is_empty()) {
                let ors: Vec<serde_json::Value> = cols
                    .iter()
                    .filter(|c| c.as_str() != "_id")
                    .take(6)
                    .map(|c| {
                        serde_json::json!({ c: { "$regex": trimmed, "$options": "i" } })
                    })
                    .collect();
                if !ors.is_empty() {
                    cmd.insert("filter".to_string(), serde_json::json!({ "$or": ors }));
                }
            }
        }
        if let Some(sc) = sort_col {
            let dir = if sort_desc { -1 } else { 1 };
            cmd.insert("sort".to_string(), serde_json::json!({ sc: dir }));
        }
        cmd.insert("limit".to_string(), serde_json::json!(limit));
        if offset > 0 {
            cmd.insert("skip".to_string(), serde_json::json!(offset));
        }
        return serde_json::Value::Object(cmd).to_string();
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
                        DbEngineKind::Postgres | DbEngineKind::DuckDb => {
                            format!("CAST({qc} AS TEXT) ILIKE '{pat}'")
                        }
                        DbEngineKind::Sqlite => format!("CAST({qc} AS TEXT) LIKE '{pat}'"),
                        DbEngineKind::ClickHouse => {
                            format!("positionCaseInsensitive(toString({qc}), '{}') > 0", trimmed_filter.replace('\'', "''"))
                        }
                        DbEngineKind::Mssql => format!("CAST({qc} AS NVARCHAR(MAX)) LIKE N'{pat}'"),
                        DbEngineKind::Oracle => format!("TO_CHAR({qc}) LIKE '{pat}'"),
                        _ => format!("CAST({qc} AS CHAR) LIKE '{pat}'"),
                    }
                })
                .collect();
            sql.push_str(&format!(" WHERE ({})", preds.join(" OR ")));
        }
    }

    if let Some(sc) = sort_col {
        let dir = if sort_desc { "DESC" } else { "ASC" };
        sql.push_str(&format!(" ORDER BY {} {dir}", kind.quote_ident(sc)));
    }
    match kind {
        DbEngineKind::Mssql => {
            if sort_col.is_none() {
                sql.push_str(" ORDER BY (SELECT NULL)");
            }
            sql.push_str(&format!(" OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY;"));
        }
        DbEngineKind::Oracle => {
            sql.push_str(&format!(" OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY"));
        }
        _ => {
            sql.push_str(&format!(" LIMIT {limit} OFFSET {offset};"));
        }
    }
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
    if kind == DbEngineKind::MongoDb {
        let mut doc = serde_json::Map::new();
        for (c, v) in columns.iter().zip(values.iter()) {
            let jv = match v {
                Some(s) => serde_json::from_str::<serde_json::Value>(s)
                    .unwrap_or_else(|_| serde_json::Value::String(s.clone())),
                None => serde_json::Value::Null,
            };
            doc.insert(c.clone(), jv);
        }
        return serde_json::json!({
            "insert": table,
            "documents": [serde_json::Value::Object(doc)]
        })
        .to_string();
    }
    let qt = kind.quote_ident(table);
    if columns.is_empty() {
        return match kind {
            DbEngineKind::Sqlite
            | DbEngineKind::Postgres
            | DbEngineKind::Mssql
            | DbEngineKind::DuckDb => {
                format!("INSERT INTO {qt} DEFAULT VALUES;")
            }
            DbEngineKind::Mysql | DbEngineKind::MariaDb | DbEngineKind::ClickHouse => {
                format!("INSERT INTO {qt} () VALUES ();")
            }
            DbEngineKind::Oracle => format!("INSERT INTO {qt} VALUES (DEFAULT)"),
            DbEngineKind::Redis | DbEngineKind::MongoDb => String::new(),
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
        DbEngineKind::Mysql | DbEngineKind::MariaDb => {
            execute_db_query_blocking(profile, "SELECT VERSION();")
        }
        DbEngineKind::Redis => execute_redis_query_profile(profile, "PING", started),
        DbEngineKind::MongoDb => execute_mongodb_query(profile, "{\"buildInfo\": 1}", started),
        DbEngineKind::Mssql => execute_db_query_blocking(profile, "SELECT @@VERSION AS version;"),
        DbEngineKind::ClickHouse => execute_db_query_blocking(profile, "SELECT version();"),
        DbEngineKind::Oracle => {
            execute_db_query_blocking(profile, "SELECT banner FROM v$version WHERE ROWNUM = 1")
        }
        DbEngineKind::DuckDb => execute_db_query_blocking(profile, "SELECT version();"),
    };
    if let Some(err) = res.error {
        (false, err)
    } else {
        let ver = if profile.kind == DbEngineKind::MongoDb {
            res.rows
                .iter()
                .find(|r| r.first().is_some_and(|k| k == "version"))
                .and_then(|r| r.get(1))
                .cloned()
                .unwrap_or_else(|| "MongoDB Connected".to_string())
        } else {
            res.rows
                .first()
                .and_then(|r| r.first())
                .cloned()
                .unwrap_or_else(|| "Connected".to_string())
        };
        let short_ver: String = ver.lines().next().unwrap_or(&ver).chars().take(90).collect();
        (true, format!("OK ({}ms): {short_ver}", res.duration_ms))
    }
}

pub fn fetch_tables_blocking(profile: &DbConnectionProfile) -> (Vec<DbTableEntry>, DbQueryResult) {
    let started = Instant::now();
    if profile.kind == DbEngineKind::Redis {
        return fetch_redis_keys_blocking(profile, started);
    }
    if profile.kind == DbEngineKind::MongoDb {
        return fetch_mongodb_collections_blocking(profile, started);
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
            let hint = if !kind_str.is_empty() && profile.kind == DbEngineKind::ClickHouse {
                row.get(1).cloned().unwrap_or_else(|| "TABLE".to_string())
            } else if obj_kind == DbObjectKind::View {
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
        DbEngineKind::Mysql | DbEngineKind::MariaDb => {
            let qt = profile.kind.quote_ident(table);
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
                .unwrap_or_else(|| reconstruct_ddl(profile.kind, &schema));
        }
        DbEngineKind::Mssql => {
            let lit = sql_literal(Some(table));
            let sql = format!(
                "SELECT c.COLUMN_NAME, c.DATA_TYPE, c.IS_NULLABLE, ISNULL(c.COLUMN_DEFAULT, ''), \
                 CASE WHEN kcu.COLUMN_NAME IS NOT NULL THEN '1' ELSE '0' END \
                 FROM INFORMATION_SCHEMA.COLUMNS c \
                 LEFT JOIN INFORMATION_SCHEMA.KEY_COLUMN_USAGE kcu \
                   ON c.TABLE_NAME = kcu.TABLE_NAME AND c.COLUMN_NAME = kcu.COLUMN_NAME \
                   AND OBJECTPROPERTY(OBJECT_ID(kcu.CONSTRAINT_SCHEMA + '.' + QUOTENAME(kcu.CONSTRAINT_NAME)), 'IsPrimaryKey') = 1 \
                 WHERE c.TABLE_NAME = {lit} \
                 ORDER BY c.ORDINAL_POSITION;"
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
            schema.ddl = reconstruct_ddl(DbEngineKind::Mssql, &schema);
        }
        DbEngineKind::ClickHouse => {
            let qt = DbEngineKind::ClickHouse.quote_ident(table);
            let res = execute_db_query_blocking(profile, &format!("DESCRIBE TABLE {qt};"));
            for r in &res.rows {
                let dtype = r.get(1).cloned().unwrap_or_default();
                let nullable = dtype.starts_with("Nullable(");
                schema.columns.push(DbColumnInfo {
                    name: r.first().cloned().unwrap_or_default(),
                    data_type: dtype,
                    nullable,
                    default_value: r.get(3).filter(|v| !v.is_empty() && v.as_str() != "NULL").cloned(),
                    is_primary_key: false,
                    extra: r.get(2).cloned().unwrap_or_default(),
                });
            }
            let ddl_res = execute_db_query_blocking(profile, &format!("SHOW CREATE TABLE {qt};"));
            schema.ddl = ddl_res
                .rows
                .first()
                .and_then(|r| r.first())
                .cloned()
                .unwrap_or_else(|| reconstruct_ddl(DbEngineKind::ClickHouse, &schema));
        }
        DbEngineKind::Oracle => {
            let lit = sql_literal(Some(&table.to_ascii_uppercase()));
            let sql = format!(
                "SELECT column_name, data_type, nullable, data_default FROM user_tab_columns WHERE table_name = {lit} ORDER BY column_id"
            );
            let res = execute_db_query_blocking(profile, &sql);
            for r in &res.rows {
                schema.columns.push(DbColumnInfo {
                    name: r.first().cloned().unwrap_or_default(),
                    data_type: r.get(1).cloned().unwrap_or_default(),
                    nullable: r.get(2).is_some_and(|v| v.eq_ignore_ascii_case("Y")),
                    default_value: r.get(3).filter(|v| !v.is_empty() && v.as_str() != "NULL").cloned(),
                    is_primary_key: false,
                    extra: String::new(),
                });
            }
            schema.ddl = reconstruct_ddl(DbEngineKind::Oracle, &schema);
        }
        DbEngineKind::DuckDb => {
            let qt = DbEngineKind::DuckDb.quote_ident(table);
            let res = execute_db_query_blocking(profile, &format!("DESCRIBE {qt};"));
            for r in &res.rows {
                // column_name, column_type, null, key, default, extra
                let is_pk = r.get(3).is_some_and(|v| v.eq_ignore_ascii_case("PRI"));
                schema.columns.push(DbColumnInfo {
                    name: r.first().cloned().unwrap_or_default(),
                    data_type: r.get(1).cloned().unwrap_or_default(),
                    nullable: r.get(2).is_some_and(|v| v.eq_ignore_ascii_case("YES")),
                    default_value: r.get(4).filter(|v| !v.is_empty() && v.as_str() != "NULL").cloned(),
                    is_primary_key: is_pk,
                    extra: if is_pk { "PK".to_string() } else { String::new() },
                });
            }
            schema.ddl = reconstruct_ddl(DbEngineKind::DuckDb, &schema);
        }
        DbEngineKind::MongoDb => {
            let parsed = parse_db_uri(DbEngineKind::MongoDb, &profile.target);
            if let Ok(resp) = crate::db_protocols::run_mongodb_command(
                &profile.target,
                &parsed,
                vec![
                    ("find".to_string(), crate::db_protocols::BsonVal::Str(table.to_string())),
                    ("limit".to_string(), crate::db_protocols::BsonVal::Int32(20)),
                ],
            ) {
                let mut field_types: HashMap<String, String> = HashMap::new();
                if let Some(crate::db_protocols::BsonVal::Array(docs)) =
                    resp.doc_get("cursor").and_then(|c| c.doc_get("firstBatch"))
                {
                    for doc in docs {
                        if let crate::db_protocols::BsonVal::Doc(fields) = doc {
                            for (k, v) in fields {
                                field_types
                                    .entry(k.clone())
                                    .or_insert_with(|| v.bson_type_name().to_string());
                            }
                        }
                    }
                }
                let mut keys: Vec<String> = field_types.keys().cloned().collect();
                keys.sort_by(|a, b| {
                    if a == "_id" {
                        std::cmp::Ordering::Less
                    } else if b == "_id" {
                        std::cmp::Ordering::Greater
                    } else {
                        a.cmp(b)
                    }
                });
                for k in keys {
                    let is_pk = k == "_id";
                    schema.columns.push(DbColumnInfo {
                        name: k.clone(),
                        data_type: field_types.get(&k).cloned().unwrap_or_else(|| "any".to_string()),
                        nullable: !is_pk,
                        default_value: None,
                        is_primary_key: is_pk,
                        extra: if is_pk { "ObjectId".to_string() } else { String::new() },
                    });
                }
            }
            if let Ok(idx_resp) = crate::db_protocols::run_mongodb_command(
                &profile.target,
                &parsed,
                vec![(
                    "listIndexes".to_string(),
                    crate::db_protocols::BsonVal::Str(table.to_string()),
                )],
            ) {
                if let Some(crate::db_protocols::BsonVal::Array(idxs)) =
                    idx_resp.doc_get("cursor").and_then(|c| c.doc_get("firstBatch"))
                {
                    for idx in idxs {
                        let name = idx
                            .doc_get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let unique = idx
                            .doc_get("unique")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(name == "_id_");
                        let cols = idx
                            .doc_get("key")
                            .map(|v| v.to_json().to_string())
                            .unwrap_or_default();
                        schema.indexes.push(DbIndexInfo {
                            name,
                            unique,
                            columns: cols,
                        });
                    }
                }
            }
            schema.ddl = format!("// MongoDB Collection: {table}\ndb.{table}.find({{}})");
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
        DbEngineKind::Mysql | DbEngineKind::MariaDb => execute_mysql_query(profile, query, started),
        DbEngineKind::Redis => execute_redis_query_profile(profile, query, started),
        DbEngineKind::MongoDb => execute_mongodb_query(profile, query, started),
        DbEngineKind::Mssql => execute_mssql_query(profile, query, started),
        DbEngineKind::ClickHouse => execute_clickhouse_query(profile, query, started),
        DbEngineKind::Oracle => execute_oracle_query(profile, query, started),
        DbEngineKind::DuckDb => execute_duckdb_query(&profile.target, query, started),
    }
}

fn container_runtime_bin(profile: &DbConnectionProfile) -> &str {
    profile.container_runtime.as_deref().unwrap_or("docker")
}

fn execute_postgres_query(
    profile: &DbConnectionProfile,
    query: &str,
    started: Instant,
) -> DbQueryResult {
    let parsed = parse_db_uri(DbEngineKind::Postgres, &profile.target);
    let mut wire_err: Option<String> = None;

    // 1. Prefer Pure-Rust PostgreSQL Wire Protocol v3.0 when host port is reachable
    if parsed.port > 0 {
        match crate::db_protocols::execute_postgres_wire(&parsed, query, started) {
            Ok(res) => return res,
            Err(err) => wire_err = Some(err),
        }
    }

    // 2. Fallback to Docker / Podman container exec (`psql` inside container)
    if let Some(container) = &profile.docker_container {
        let mut dcmd = Command::new(container_runtime_bin(profile));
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
            return parse_tsv_db_output(out.status.success(), &out.stdout, &out.stderr, started);
        }
    }

    // 3. Fallback to host `psql` CLI (supports TLS/SSL cloud endpoints like RDS/Supabase/Neon)
    if parsed.port > 0 {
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
        if let Ok(out) = cmd.output() {
            return parse_tsv_db_output(out.status.success(), &out.stdout, &out.stderr, started);
        }
    }

    DbQueryResult {
        duration_ms: started.elapsed().as_millis() as u64,
        error: Some(wire_err.unwrap_or_else(|| "PostgreSQL connection failed".to_string())),
        ..Default::default()
    }
}

fn execute_mysql_query(
    profile: &DbConnectionProfile,
    query: &str,
    started: Instant,
) -> DbQueryResult {
    let parsed = parse_db_uri(profile.kind, &profile.target);
    let mut wire_err: Option<String> = None;

    // 1. Prefer Pure-Rust MySQL / MariaDB Wire Protocol v10
    if parsed.port > 0 {
        match crate::db_protocols::execute_mysql_wire(&parsed, query, started) {
            Ok(res) => return res,
            Err(err) => wire_err = Some(err),
        }
    }

    let cli_bins: &[&str] = if profile.kind == DbEngineKind::MariaDb {
        &["mariadb", "mysql"]
    } else {
        &["mysql", "mariadb"]
    };

    // 2. Fallback to Docker / Podman container exec (supports both `mariadb` & `mysql` binaries)
    if let Some(container) = &profile.docker_container {
        for bin in cli_bins {
            let mut dcmd = Command::new(container_runtime_bin(profile));
            dcmd.arg("exec");
            if !parsed.password.is_empty() {
                dcmd.arg("-e").arg(format!("MYSQL_PWD={}", parsed.password));
            }
            dcmd.arg(container)
                .arg(bin)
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
                let se = String::from_utf8_lossy(&out.stderr);
                if !out.status.success()
                    && (se.contains("executable file not found") || se.contains("not found"))
                {
                    continue;
                }
                return parse_tsv_db_output(out.status.success(), &out.stdout, &out.stderr, started);
            }
        }
    }

    // 3. Fallback to host `mysql` / `mariadb` CLI
    if parsed.port > 0 {
        let port_str = parsed.port.to_string();
        for bin in cli_bins {
            let mut cmd = Command::new(bin);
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
            if let Ok(out) = cmd.output() {
                return parse_tsv_db_output(out.status.success(), &out.stdout, &out.stderr, started);
            }
        }
    }

    DbQueryResult {
        duration_ms: started.elapsed().as_millis() as u64,
        error: Some(wire_err.unwrap_or_else(|| "MySQL/MariaDB connection failed".to_string())),
        ..Default::default()
    }
}

fn fetch_mongodb_collections_blocking(
    profile: &DbConnectionProfile,
    started: Instant,
) -> (Vec<DbTableEntry>, DbQueryResult) {
    let res = execute_mongodb_query(profile, "show collections", started);
    let mut entries = Vec::new();
    if res.error.is_none() {
        let name_col = res
            .columns
            .iter()
            .position(|c| c == "name")
            .unwrap_or(0);
        for row in &res.rows {
            if let Some(name) = row.get(name_col).filter(|s| !s.is_empty()) {
                entries.push(DbTableEntry {
                    name: name.clone(),
                    kind: DbObjectKind::Collection,
                    meta_hint: "COLL".to_string(),
                });
            }
        }
    }
    (entries, res)
}

fn execute_mongodb_query(
    profile: &DbConnectionProfile,
    query: &str,
    started: Instant,
) -> DbQueryResult {
    let parsed = parse_db_uri(DbEngineKind::MongoDb, &profile.target);
    let mut wire_err: Option<String> = None;

    // 1. Pure-Rust MongoDB OP_MSG (opcode 2013) + BSON + SCRAM-SHA-256
    if parsed.port > 0 {
        match crate::db_protocols::execute_mongodb_wire(&profile.target, &parsed, query, started) {
            Ok(res) => return res,
            Err(err) => wire_err = Some(err),
        }
    }

    // 2. Fallback to Docker / Podman `mongosh` or `mongo`
    if let Some(container) = &profile.docker_container {
        let js_eval = format!(
            "JSON.stringify(db.runCommand({}))",
            if query.trim().starts_with('{') {
                query.trim().to_string()
            } else {
                "{\"listCollections\":1,\"nameOnly\":true}".to_string()
            }
        );
        for bin in ["mongosh", "mongo"] {
            let mut dcmd = Command::new(container_runtime_bin(profile));
            dcmd.args(["exec", container, bin, "--quiet"]);
            if !parsed.database.is_empty() {
                dcmd.arg(&parsed.database);
            }
            if !parsed.user.is_empty() {
                dcmd.args(["-u", &parsed.user]);
            }
            if !parsed.password.is_empty() {
                dcmd.args(["-p", &parsed.password]);
            }
            dcmd.args(["--eval", &js_eval])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(target_os = "windows")]
            {
                dcmd.creation_flags(CREATE_NO_WINDOW);
            }
            if let Ok(out) = dcmd.output() {
                if out.status.success() {
                    let txt = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                        let bson = crate::db_protocols::BsonVal::from_json(&v);
                        if let Some(crate::db_protocols::BsonVal::Array(batch)) =
                            bson.doc_get("cursor").and_then(|c| c.doc_get("firstBatch"))
                        {
                            return crate::db_protocols::mongodb_docs_to_result(
                                batch,
                                started,
                                "document",
                            );
                        }
                    }
                    return DbQueryResult {
                        columns: vec!["result".to_string()],
                        rows: vec![vec![txt]],
                        null_cells: vec![vec![false]],
                        duration_ms: started.elapsed().as_millis() as u64,
                        affected_rows: Some(1),
                        status_message: format!("OK ({}ms, {bin})", started.elapsed().as_millis()),
                        error: None,
                    };
                }
            }
        }
    }

    DbQueryResult {
        duration_ms: started.elapsed().as_millis() as u64,
        error: Some(wire_err.unwrap_or_else(|| "MongoDB connection failed".to_string())),
        ..Default::default()
    }
}

fn execute_clickhouse_query(
    profile: &DbConnectionProfile,
    query: &str,
    started: Instant,
) -> DbQueryResult {
    let parsed = parse_db_uri(DbEngineKind::ClickHouse, &profile.target);
    let mut http_err: Option<String> = None;

    // 1. Pure-Rust ClickHouse HTTP/1.1 (`JSONCompact`)
    if parsed.port > 0 {
        match crate::db_protocols::execute_clickhouse_http(&parsed, query, started) {
            Ok(res) => return res,
            Err(err) => http_err = Some(err),
        }
    }

    // 2. Fallback to Docker / Podman `clickhouse-client`
    if let Some(container) = &profile.docker_container {
        let mut dcmd = Command::new(container_runtime_bin(profile));
        dcmd.args(["exec", container, "clickhouse-client", "--format", "TabSeparatedWithNames"]);
        if !parsed.user.is_empty() {
            dcmd.args(["--user", &parsed.user]);
        }
        if !parsed.password.is_empty() {
            dcmd.args(["--password", &parsed.password]);
        }
        if !parsed.database.is_empty() {
            dcmd.args(["--database", &parsed.database]);
        }
        dcmd.args(["--query", query])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(target_os = "windows")]
        {
            dcmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(out) = dcmd.output() {
            return parse_tsv_db_output(out.status.success(), &out.stdout, &out.stderr, started);
        }
    }

    // 3. Fallback to host `clickhouse-client`
    if parsed.port > 0 {
        let mut cmd = Command::new("clickhouse-client");
        cmd.args([
            "--host",
            &parsed.host,
            "--format",
            "TabSeparatedWithNames",
            "--query",
            query,
        ]);
        if !parsed.user.is_empty() {
            cmd.args(["--user", &parsed.user]);
        }
        if !parsed.password.is_empty() {
            cmd.args(["--password", &parsed.password]);
        }
        if !parsed.database.is_empty() {
            cmd.args(["--database", &parsed.database]);
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(target_os = "windows")]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(out) = cmd.output() {
            return parse_tsv_db_output(out.status.success(), &out.stdout, &out.stderr, started);
        }
    }

    DbQueryResult {
        duration_ms: started.elapsed().as_millis() as u64,
        error: Some(http_err.unwrap_or_else(|| "ClickHouse connection failed".to_string())),
        ..Default::default()
    }
}

fn execute_mssql_query(
    profile: &DbConnectionProfile,
    query: &str,
    started: Instant,
) -> DbQueryResult {
    let parsed = parse_db_uri(DbEngineKind::Mssql, &profile.target);
    let mut last_err: Option<String> = None;

    // 1. On Windows: built-in .NET `System.Data.SqlClient` via PowerShell (zero installation needed!)
    #[cfg(target_os = "windows")]
    if parsed.port > 0 {
        let ps_script = r#"
$ErrorActionPreference = 'Stop'
$hostName = $env:IDE_MSSQL_HOST
$port = $env:IDE_MSSQL_PORT
$db = $env:IDE_MSSQL_DB
$user = $env:IDE_MSSQL_USER
$pass = $env:IDE_MSSQL_PASS
$sql = $env:IDE_MSSQL_SQL
$builder = New-Object System.Data.SqlClient.SqlConnectionStringBuilder
$builder['Data Source'] = "$hostName,$port"
if ($db) { $builder['Initial Catalog'] = $db }
if ($user) {
    $builder['User ID'] = $user
    $builder['Password'] = $pass
} else {
    $builder['Integrated Security'] = $true
}
$builder['Connect Timeout'] = 5
$builder['TrustServerCertificate'] = $true
$conn = New-Object System.Data.SqlClient.SqlConnection($builder.ConnectionString)
$conn.Open()
try {
    $cmd = $conn.CreateCommand()
    $cmd.CommandTimeout = 15
    $cmd.CommandText = $sql
    $reader = $cmd.ExecuteReader()
    $cols = @()
    for ($i = 0; $i -lt $reader.FieldCount; $i++) { $cols += $reader.GetName($i) }
    $rows = New-Object System.Collections.ArrayList
    $nulls = New-Object System.Collections.ArrayList
    while ($reader.Read()) {
        $r = @()
        $n = @()
        for ($i = 0; $i -lt $reader.FieldCount; $i++) {
            if ($reader.IsDBNull($i)) { $r += 'NULL'; $n += $true }
            else { $r += [string]$reader.GetValue($i); $n += $false }
        }
        [void]$rows.Add($r)
        [void]$nulls.Add($n)
    }
    $rc = if ($reader.RecordsAffected -ge 0) { $reader.RecordsAffected } else { $rows.Count }
    $reader.Close()
    @{ columns = $cols; rows = $rows; nulls = $nulls; rowcount = $rc } | ConvertTo-Json -Depth 6 -Compress
} finally {
    $conn.Close()
}
"#;
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", ps_script])
            .env("IDE_MSSQL_HOST", &parsed.host)
            .env("IDE_MSSQL_PORT", parsed.port.to_string())
            .env("IDE_MSSQL_DB", &parsed.database)
            .env("IDE_MSSQL_USER", &parsed.user)
            .env("IDE_MSSQL_PASS", &parsed.password)
            .env("IDE_MSSQL_SQL", query)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                if let Some(res) = parse_json_db_output(&out.stdout, started) {
                    return res;
                }
            } else {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                if !err.is_empty() {
                    last_err = Some(err);
                }
            }
        }
    }

    // 2. Fallback to Docker / Podman `sqlcmd` inside container
    if let Some(container) = &profile.docker_container {
        for bin in [
            "/opt/mssql-tools18/bin/sqlcmd",
            "/opt/mssql-tools/bin/sqlcmd",
            "sqlcmd",
        ] {
            let mut dcmd = Command::new(container_runtime_bin(profile));
            dcmd.args(["exec", container, bin, "-S", "localhost", "-C", "-s", "\t", "-W"]);
            if !parsed.user.is_empty() {
                dcmd.args(["-U", &parsed.user]);
            }
            if !parsed.password.is_empty() {
                dcmd.args(["-P", &parsed.password]);
            }
            if !parsed.database.is_empty() {
                dcmd.args(["-d", &parsed.database]);
            }
            dcmd.args(["-Q", query])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(target_os = "windows")]
            {
                dcmd.creation_flags(CREATE_NO_WINDOW);
            }
            if let Ok(out) = dcmd.output() {
                let se = String::from_utf8_lossy(&out.stderr);
                if !out.status.success()
                    && (se.contains("no such file") || se.contains("not found"))
                {
                    continue;
                }
                return parse_sqlcmd_output(out.status.success(), &out.stdout, &out.stderr, started);
            }
        }
    }

    // 3. Fallback to host `sqlcmd`
    if parsed.port > 0 {
        let mut cmd = Command::new("sqlcmd");
        cmd.args([
            "-S",
            &format!("{},{}", parsed.host, parsed.port),
            "-C",
            "-s",
            "\t",
            "-W",
        ]);
        if !parsed.user.is_empty() {
            cmd.args(["-U", &parsed.user]);
        } else {
            cmd.arg("-E");
        }
        if !parsed.password.is_empty() {
            cmd.args(["-P", &parsed.password]);
        }
        if !parsed.database.is_empty() {
            cmd.args(["-d", &parsed.database]);
        }
        cmd.args(["-Q", query])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(target_os = "windows")]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(out) = cmd.output() {
            return parse_sqlcmd_output(out.status.success(), &out.stdout, &out.stderr, started);
        }
    }

    DbQueryResult {
        duration_ms: started.elapsed().as_millis() as u64,
        error: Some(
            last_err.unwrap_or_else(|| "SQL Server connection failed (`sqlcmd` / SqlClient)".to_string()),
        ),
        ..Default::default()
    }
}

fn parse_sqlcmd_output(
    ok: bool,
    stdout: &[u8],
    stderr: &[u8],
    started: Instant,
) -> DbQueryResult {
    // Filter sqlcmd separator line (`----\t----`) and trailing `(N rows affected)`
    let text = String::from_utf8_lossy(stdout);
    let cleaned: Vec<&str> = text
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty()
                && !t.chars().all(|c| c == '-' || c == '\t' || c == ' ')
                && !(t.starts_with('(') && t.ends_with("affected)"))
        })
        .collect();
    let joined = cleaned.join("\n");
    parse_tsv_db_output(ok, joined.as_bytes(), stderr, started)
}

fn execute_oracle_query(
    profile: &DbConnectionProfile,
    query: &str,
    started: Instant,
) -> DbQueryResult {
    let parsed = parse_db_uri(DbEngineKind::Oracle, &profile.target);
    let connect_str = format!(
        "{}/{}@{}:{}/{}",
        if parsed.user.is_empty() { "system" } else { &parsed.user },
        parsed.password,
        parsed.host,
        if parsed.port == 0 { 1521 } else { parsed.port },
        if parsed.database.is_empty() { "FREEPDB1" } else { &parsed.database }
    );
    let script = format!(
        "SET PAGESIZE 50000\nSET LINESIZE 32767\nSET FEEDBACK OFF\nSET COLSEP '\t'\nSET UNDERLINE OFF\nSET TRIMSPOOL ON\nSET TRIMOUT ON\n{};\nEXIT;\n",
        query.trim().trim_end_matches(';')
    );

    // 1. Try Docker / Podman `sqlplus` when container is set
    if let Some(container) = &profile.docker_container {
        let local_conn = format!(
            "{}/{}@localhost:1521/{}",
            if parsed.user.is_empty() { "system" } else { &parsed.user },
            parsed.password,
            if parsed.database.is_empty() { "FREEPDB1" } else { &parsed.database }
        );
        let mut dcmd = Command::new(container_runtime_bin(profile));
        dcmd.args(["exec", "-i", container, "sqlplus", "-S", &local_conn])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(target_os = "windows")]
        {
            dcmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(mut child) = dcmd.spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(script.as_bytes());
            }
            if let Ok(out) = child.wait_with_output() {
                return parse_tsv_db_output(out.status.success(), &out.stdout, &out.stderr, started);
            }
        }
    }

    // 2. Try host `sqlplus` or `sql` (SQLcl)
    for bin in ["sqlplus", "sql"] {
        let mut cmd = Command::new(bin);
        cmd.args(["-S", &connect_str])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(target_os = "windows")]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(mut child) = cmd.spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(script.as_bytes());
            }
            if let Ok(out) = child.wait_with_output() {
                return parse_tsv_db_output(out.status.success(), &out.stdout, &out.stderr, started);
            }
        }
    }

    // 3. Try Python `oracledb` driver if installed
    let py_script = r#"import json, sys
try:
    import oracledb as odb
except Exception:
    import cx_Oracle as odb
user, pw, dsn, sql = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]
con = odb.connect(user=user, password=pw, dsn=dsn)
cur = con.cursor()
cur.execute(sql.rstrip(';'))
cols = [d[0] for d in (cur.description or [])]
fetched = cur.fetchall() if cur.description else []
rows = [[str(c) if c is not None else "NULL" for c in r] for r in fetched]
nulls = [[c is None for c in r] for r in fetched]
con.commit()
print(json.dumps({"columns": cols, "rows": rows, "nulls": nulls, "rowcount": len(rows)}))
"#;
    let dsn = format!(
        "{}:{}/{}",
        parsed.host,
        if parsed.port == 0 { 1521 } else { parsed.port },
        if parsed.database.is_empty() { "FREEPDB1" } else { &parsed.database }
    );
    for py_bin in ["py", "python3", "python"] {
        let mut cmd = Command::new(py_bin);
        cmd.args(["-c", py_script, &parsed.user, &parsed.password, &dsn, query])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(target_os = "windows")]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                if let Some(res) = parse_json_db_output(&out.stdout, started) {
                    return res;
                }
            }
        }
    }

    DbQueryResult {
        duration_ms: started.elapsed().as_millis() as u64,
        error: Some("Oracle requires `sqlplus`, `sql` (SQLcl), Python `oracledb`, or a Docker Oracle container.".to_string()),
        ..Default::default()
    }
}

fn execute_duckdb_query(target: &str, query: &str, started: Instant) -> DbQueryResult {
    // 1. Prefer Python `duckdb` module for exact JSON + NULL masks
    let py_script = r#"import duckdb, json, sys
db, sql = sys.argv[1], sys.argv[2]
con = duckdb.connect(db)
cur = con.execute(sql)
cols = [d[0] for d in (cur.description or [])]
fetched = cur.fetchall() if cur.description else []
rows = [[str(c) if c is not None else "NULL" for c in r] for r in fetched]
nulls = [[c is None for c in r] for r in fetched]
print(json.dumps({"columns": cols, "rows": rows, "nulls": nulls, "rowcount": len(rows)}))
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
            if out.status.success() {
                if let Some(res) = parse_json_db_output(&out.stdout, started) {
                    return res;
                }
            }
        }
    }

    // 2. Fallback to `duckdb` CLI
    let mut cli = Command::new("duckdb");
    cli.args(["-header", "-separator", "\t", "-nullvalue", "NULL", target, "-c", query])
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
        error: Some("Neither `duckdb` CLI nor Python `duckdb` package is installed.".to_string()),
        ..Default::default()
    }
}

fn parse_json_db_output(stdout: &[u8], started: Instant) -> Option<DbQueryResult> {
    let val = serde_json::from_slice::<serde_json::Value>(stdout).ok()?;
    let elapsed = started.elapsed().as_millis() as u64;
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
                .map(|cells| cells.iter().map(|x| x.as_bool().unwrap_or(false)).collect())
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
    Some(DbQueryResult {
        columns,
        rows,
        null_cells,
        duration_ms: elapsed,
        affected_rows: rowcount,
        status_message: msg,
        error: None,
    })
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
        if !parsed.user.is_empty() {
            write_resp_command(&mut stream, &["AUTH", &parsed.user, &parsed.password])
                .map_err(|e| e.to_string())?;
            let mut r = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
            if let RespValue::Error(e) = read_resp_value(&mut r)? {
                // Fallback to legacy single-argument AUTH for Redis < 6
                if e.to_ascii_lowercase().contains("wrong number of arguments") {
                    write_resp_command(&mut stream, &["AUTH", &parsed.password])
                        .map_err(|e2| e2.to_string())?;
                    if let RespValue::Error(e2) = read_resp_value(&mut r)? {
                        return Err(format!("Redis AUTH failed: {e2}"));
                    }
                } else {
                    return Err(format!("Redis AUTH failed: {e}"));
                }
            }
        } else {
            write_resp_command(&mut stream, &["AUTH", &parsed.password])
                .map_err(|e| e.to_string())?;
            let mut r = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
            if let RespValue::Error(e) = read_resp_value(&mut r)? {
                return Err(format!("Redis AUTH failed: {e}"));
            }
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

fn execute_redis_query_profile(
    profile: &DbConnectionProfile,
    query: &str,
    started: Instant,
) -> DbQueryResult {
    let parsed = parse_db_uri(DbEngineKind::Redis, &profile.target);
    if parsed.port > 0 {
        let res = execute_redis_query(&profile.target, query, started);
        if res.error.is_none() || profile.docker_container.is_none() {
            return res;
        }
    }
    if let Some(container) = &profile.docker_container {
        let args = split_redis_args(query);
        for bin in ["redis-cli", "valkey-cli"] {
            let mut dcmd = Command::new(container_runtime_bin(profile));
            dcmd.args(["exec", container, bin, "--raw"]);
            if !parsed.password.is_empty() {
                dcmd.args(["-a", &parsed.password, "--no-auth-warning"]);
            }
            if !parsed.database.is_empty() {
                dcmd.args(["-n", &parsed.database]);
            }
            dcmd.args(&args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(target_os = "windows")]
            {
                dcmd.creation_flags(CREATE_NO_WINDOW);
            }
            if let Ok(out) = dcmd.output() {
                if out.status.success() {
                    let lines: Vec<Vec<String>> = String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .map(|l| vec![l.to_string()])
                        .collect();
                    let count = lines.len();
                    let elapsed = started.elapsed().as_millis() as u64;
                    return DbQueryResult {
                        columns: vec!["result".to_string()],
                        rows: lines,
                        null_cells: Vec::new(),
                        duration_ms: elapsed,
                        affected_rows: Some(count),
                        status_message: format!("{count} line(s) in {elapsed}ms ({bin})"),
                        error: None,
                    };
                }
            }
        }
    }
    execute_redis_query(&profile.target, query, started)
}

fn fetch_redis_keys_blocking(
    profile: &DbConnectionProfile,
    started: Instant,
) -> (Vec<DbTableEntry>, DbQueryResult) {
    let parsed = parse_db_uri(DbEngineKind::Redis, &profile.target);
    if parsed.port == 0 && profile.docker_container.is_some() {
        let res = execute_redis_query_profile(profile, "SCAN 0 COUNT 150", started);
        let entries: Vec<DbTableEntry> = res
            .rows
            .iter()
            .skip(1) // first line from redis-cli --raw SCAN is cursor
            .filter_map(|r| r.first())
            .filter(|k| !k.is_empty())
            .map(|k| DbTableEntry {
                name: k.clone(),
                kind: DbObjectKind::RedisKey,
                meta_hint: "key".to_string(),
            })
            .collect();
        return (entries, res);
    }
    let (mut stream, _) = match connect_redis(&profile.target) {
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

    #[test]
    fn parses_docker_inspect_json_for_all_common_database_engines_and_ignores_non_db() {
        let raw = r#"[
            {
                "Name": "/light-ai-postgres",
                "Config": {
                    "Image": "postgres:16-alpine",
                    "Env": ["POSTGRES_USER=app", "POSTGRES_PASSWORD=pw1", "POSTGRES_DB=lightai"]
                },
                "State": {"Running": true, "Status": "running"},
                "NetworkSettings": {"Ports": {"5432/tcp": [{"HostIp": "0.0.0.0", "HostPort": "15432"}]}}
            },
            {
                "Name": "/shop-mariadb",
                "Config": {
                    "Image": "mariadb:11.4",
                    "Env": ["MARIADB_ROOT_PASSWORD=rpw", "MARIADB_DATABASE=shop"]
                },
                "State": {"Running": true, "Status": "running"},
                "NetworkSettings": {"Ports": {"3306/tcp": [{"HostPort": "13306"}]}}
            },
            {
                "Name": "/cache-redis",
                "Config": {
                    "Image": "redis:7-alpine",
                    "Cmd": ["redis-server", "--requirepass", "rsec"],
                    "Env": []
                },
                "State": {"Running": true, "Status": "running"},
                "NetworkSettings": {"Ports": {"6379/tcp": [{"HostPort": "16379"}]}}
            },
            {
                "Name": "/docs-mongo",
                "Config": {
                    "Image": "mongo:7",
                    "Env": ["MONGO_INITDB_ROOT_USERNAME=root", "MONGO_INITDB_ROOT_PASSWORD=mpw", "MONGO_INITDB_DATABASE=docs"]
                },
                "State": {"Running": true, "Status": "running"},
                "NetworkSettings": {"Ports": {"27017/tcp": [{"HostPort": "27018"}]}}
            },
            {
                "Name": "/erp-mssql",
                "Config": {
                    "Image": "mcr.microsoft.com/mssql/server:2022-latest",
                    "Env": ["MSSQL_SA_PASSWORD=Strong!Pass1"]
                },
                "State": {"Running": false, "Status": "exited"},
                "NetworkSettings": {"Ports": {"1433/tcp": [{"HostPort": "11433"}]}}
            },
            {
                "Name": "/analytics-ch",
                "Config": {
                    "Image": "clickhouse/clickhouse-server:24",
                    "Env": ["CLICKHOUSE_USER=chuser", "CLICKHOUSE_PASSWORD=chpw", "CLICKHOUSE_DB=events"]
                },
                "State": {"Running": true, "Status": "running"},
                "NetworkSettings": {"Ports": {"8123/tcp": [{"HostPort": "18123"}]}}
            },
            {
                "Name": "/ora-free",
                "Config": {
                    "Image": "gvenzl/oracle-free:23-slim",
                    "Env": ["ORACLE_PASSWORD=orapw", "ORACLE_DATABASE=FREEPDB1"]
                },
                "State": {"Running": true, "Status": "running"},
                "NetworkSettings": {"Ports": {"1521/tcp": [{"HostPort": "1521"}]}}
            },
            {
                "Name": "/video-list-db-tunnel-1",
                "Config": {"Image": "video-list-db-tunnel", "Env": []},
                "State": {"Running": true, "Status": "running"},
                "NetworkSettings": {"Ports": {}}
            },
            {
                "Name": "/frontend-node",
                "Config": {"Image": "node:22-bookworm-slim", "Env": []},
                "State": {"Running": true, "Status": "running"},
                "NetworkSettings": {"Ports": {"3000/tcp": [{"HostPort": "3000"}]}}
            },
            {
                "Name": "/video-list-api-1",
                "Config": {
                    "Image": "video-list-api",
                    "Env": ["MYSQL_HOST=db", "MYSQL_DATABASE=videos", "MYSQL_PASSWORD=secret"]
                },
                "State": {"Running": true, "Status": "running"},
                "NetworkSettings": {"Ports": {"8080/tcp": [{"HostPort": "10913"}]}}
            },
            {
                "Name": "/pgadmin-ui",
                "Config": {"Image": "dpage/pgadmin4:latest", "Env": []},
                "State": {"Running": true, "Status": "running"},
                "NetworkSettings": {"Ports": {"80/tcp": [{"HostPort": "5050"}]}}
            }
        ]"#;

        let profiles = parse_docker_inspect_json(raw, "docker");
        assert_eq!(profiles.len(), 7, "expected 7 DB containers, got {profiles:?}");

        assert!(profiles.iter().any(|p| p.kind == DbEngineKind::Postgres
            && p.docker_container.as_deref() == Some("light-ai-postgres")
            && p.target == "postgresql://app:pw1@127.0.0.1:15432/lightai"
            && p.runtime_running == Some(true)));
        assert!(profiles.iter().any(|p| p.kind == DbEngineKind::MariaDb
            && p.docker_container.as_deref() == Some("shop-mariadb")
            && p.target == "mariadb://root:rpw@127.0.0.1:13306/shop"));
        assert!(profiles.iter().any(|p| p.kind == DbEngineKind::Redis
            && p.target == "redis://:rsec@127.0.0.1:16379/0"));
        assert!(profiles.iter().any(|p| p.kind == DbEngineKind::MongoDb
            && p.target == "mongodb://root:mpw@127.0.0.1:27018/docs"));
        assert!(profiles.iter().any(|p| p.kind == DbEngineKind::Mssql
            && p.runtime_running == Some(false)
            && p.target == "mssql://sa:Strong!Pass1@127.0.0.1:11433/master"));
        assert!(profiles.iter().any(|p| p.kind == DbEngineKind::ClickHouse
            && p.target == "clickhouse://chuser:chpw@127.0.0.1:18123/events"));
        assert!(profiles.iter().any(|p| p.kind == DbEngineKind::Oracle
            && p.target == "oracle://system:orapw@127.0.0.1:1521/FREEPDB1"));
    }

    #[test]
    fn discovers_multi_engine_workspace_configs_and_builds_dialect_queries() {
        let root = make_temp_db_dir("multi-engine");
        fs::write(root.join("metrics.duckdb"), b"DUCK").unwrap();
        fs::write(
            root.join(".env"),
            "MONGODB_URI=mongodb://admin:p%40ss@127.0.0.1:27017/crm\nCLICKHOUSE_URL=clickhouse://default@127.0.0.1:8123/logs\n",
        )
        .unwrap();
        fs::write(
            root.join("appsettings.json"),
            "{\"ConnectionStrings\": {\"Default\": \"Server=localhost,1433;Database=erp;User Id=sa;Password=pw;\"}}",
        )
        .unwrap();

        let mut explorer = DatabaseExplorerState::default();
        explorer.discover_workspace_databases(&root);

        assert!(explorer.profiles.iter().any(|p| p.kind == DbEngineKind::DuckDb));
        assert!(explorer.profiles.iter().any(|p| p.kind == DbEngineKind::MongoDb));
        assert!(explorer.profiles.iter().any(|p| p.kind == DbEngineKind::ClickHouse));
        assert!(explorer.profiles.iter().any(|p| p.kind == DbEngineKind::Mssql
            && p.target == "mssql://sa:pw@localhost:1433/erp"));

        let parsed = parse_db_uri(DbEngineKind::MongoDb, "mongodb://admin:p%40ss@127.0.0.1:27017/crm");
        assert_eq!(parsed.password, "p@ss");

        let mongo_q = build_table_browse_query(
            DbEngineKind::MongoDb,
            "orders",
            "{\"status\":\"paid\"}",
            Some("created_at"),
            true,
            25,
            50,
            None,
        );
        assert!(mongo_q.contains("\"find\":\"orders\""));
        assert!(mongo_q.contains("\"limit\":25"));
        assert!(mongo_q.contains("\"skip\":50"));

        let mssql_q = build_table_browse_query(
            DbEngineKind::Mssql,
            "Users",
            "",
            None,
            false,
            20,
            0,
            None,
        );
        assert!(mssql_q.contains("SELECT * FROM [Users] ORDER BY (SELECT NULL) OFFSET 0 ROWS FETCH NEXT 20 ROWS ONLY;"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[ignore = "live local Docker probe smoke test"]
    fn live_probe_local_docker_databases_smoke() {
        let found = discover_runtime_databases();
        println!("Discovered {} runtime DB profile(s):", found.len());
        for p in &found {
            println!(
                "  - [{} / {}] {} | detail={} | running={:?}",
                p.kind.label(),
                p.source.badge(),
                p.name,
                p.source_detail,
                p.runtime_running
            );
            if p.runtime_running == Some(true) {
                let (ok, msg) = test_connection_blocking(p);
                println!("      test_connection -> ok={ok} msg={msg}");
                if ok {
                    let (tables, tbl_res) = fetch_tables_blocking(p);
                    println!(
                        "      tables ({} found, err={:?}): {:?}",
                        tables.len(),
                        tbl_res.error,
                        tables.iter().take(8).map(|t| &t.name).collect::<Vec<_>>()
                    );
                }
            }
        }
    }
}

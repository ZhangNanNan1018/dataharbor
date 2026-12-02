//! Database-wide comparison. The desktop client selects entries in a server-owned preview.
use super::streaming::{
    build_plan, preflight,
    stage::{ArchivedStage, Relation, Side, Stage},
};
use super::{compatible_keys, ensure_unchanged_profiles, reject_same_object, type_mapping};
use crate::catalogdiff::{diff_objects, ObjectSnap, SyncStatement};
use crate::data::commit_changes_on_session;
use crate::error::{AppError, AppResult};
use crate::models::{CommitRequest, Engine, RowChange, StoredProfile};
use crate::operations::OperationContext;
use crate::sqlutil::qualified_name;
use crate::state::AppState;
use crate::studio::catalog::{load_fks, load_indexes};
use crate::studio::storage::profile_of;
use crate::studio::table_data::{ensure_complete, load_all_with_ceiling_operation, CEILING};
use crate::studio::types::PairRequest;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[path = "sync_ddl.rs"]
mod ddl;
#[path = "sync_apply.rs"]
mod execution;
pub(crate) use execution::apply;

#[derive(Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SyncScope {
    pub id: String,
    pub database: String,
    pub schema: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DatabaseSyncRequest {
    pub source: SyncScope,
    pub target: SyncScope,
    pub allow_destructive: bool,
}

impl From<DatabaseSyncRequest> for PairRequest {
    fn from(req: DatabaseSyncRequest) -> Self {
        PairRequest {
            source_id: req.source.id,
            source_database: req.source.database,
            source_schema: req.source.schema,
            target_id: req.target.id,
            target_database: req.target.database,
            target_schema: req.target.schema,
            source_table: String::new(),
            target_table: String::new(),
            allow_destructive: req.allow_destructive,
            apply: false,
            delete_missing: false,
            selected_ids: Vec::new(),
            preview: true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum SyncMode {
    Structure,
    Data,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TableComparison {
    pub table: String,
    pub status: String,
    pub notes: Vec<String>,
    pub statements: Vec<SyncStatement>,
    pub dependencies: Vec<String>,
    pub target_exists: bool,
    pub inserted: usize,
    pub updated: usize,
    pub target_only: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DatabaseComparison {
    pub preview_id: String,
    pub tables: Vec<TableComparison>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TableSelection {
    pub table: String,
    pub statement_ids: Vec<String>,
}

#[derive(Debug, Serialize, Default)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TableOutcome {
    pub table: String,
    pub status: String,
    pub stages: Vec<String>,
    pub committed_rows: usize,
    pub message: String,
}

struct PlannedTable {
    summary: TableComparison,
    metadata: (Option<ObjectSnap>, Option<ObjectSnap>),
    definitions: Vec<Vec<serde_json::Value>>,
    fingerprint: Option<u64>,
    stage: Option<ArchivedStage>,
}
pub(crate) struct SavedPreview {
    request: PairRequest,
    mode: SyncMode,
    profiles: (StoredProfile, StoredProfile),
    tables: BTreeMap<String, PlannedTable>,
}

fn inspect(
    state: &AppState,
    id: &str,
    db: &str,
    schema: &str,
    name: &str,
    engine: Engine,
) -> AppResult<ObjectSnap> {
    let columns = crate::schema::list_columns(state, id, db, schema, name)?;
    if columns.is_empty() {
        return Err(AppError::msg("未能读取列定义"));
    }
    Ok(ObjectSnap {
        columns,
        indexes: load_indexes(state, id, db, schema, name, engine)?,
        foreign_keys: load_fks(state, id, db, schema, name, engine)?,
        view_sql: None,
    })
}

fn scan(
    state: &AppState,
    id: &str,
    relation: Relation,
    stage: &mut Stage,
    side: Side,
    op: &OperationContext,
) -> AppResult<u64> {
    let mut session = state.open_isolated_session(id)?;
    if session.engine().capabilities().read_snapshot {
        return stage.scan(
            side,
            &mut *session,
            &relation,
            op,
            &format!("读取 {}", relation.table),
            &mut |_| {},
        );
    }
    drop(session);
    let (columns, rows, total, truncated) = load_all_with_ceiling_operation(
        state,
        id,
        relation.database,
        relation.schema,
        relation.table,
        CEILING,
        op,
    )?;
    ensure_complete(total, rows.len(), truncated, "同步预览")?;
    if serde_json::to_value(&columns).ok() != serde_json::to_value(relation.columns).ok() {
        return Err(AppError::msg("列定义变化，请重新比对"));
    }
    stage.store_rows(side, &columns, relation.canonical_keys, rows, op)?;
    Ok(total)
}

fn plan_table(
    state: &AppState,
    req: &PairRequest,
    mode: SyncMode,
    engines: (Engine, Engine),
    source_exists: bool,
    target_exists: bool,
    op: &OperationContext,
) -> AppResult<PlannedTable> {
    let name = &req.source_table;
    let (src, dst) = engines;
    if mode == SyncMode::Data && !dst.capabilities().atomic_writes && source_exists {
        return Err(AppError::msg("目标驱动无法保证分批事务写入"));
    }
    let source = source_exists
        .then(|| {
            inspect(
                state,
                &req.source_id,
                &req.source_database,
                &req.source_schema,
                name,
                src,
            )
        })
        .transpose()?;
    let target = target_exists
        .then(|| {
            inspect(
                state,
                &req.target_id,
                &req.target_database,
                &req.target_schema,
                name,
                dst,
            )
        })
        .transpose()?;
    let qualified = qualified_name(dst, &req.target_database, &req.target_schema, name)?;
    let mut summary = TableComparison {
        table: name.clone(),
        status: "equal".into(),
        target_exists,
        ..Default::default()
    };
    let dependencies: BTreeSet<_> = source
        .iter()
        .chain(target.iter())
        .flat_map(|snap| snap.foreign_keys.iter())
        .map(|fk| fk.ref_table.clone())
        .filter(|parent| parent != name)
        .collect();
    summary.dependencies = dependencies.into_iter().collect();
    let mut definitions = Vec::new();
    for (exists, engine, id, db) in [
        (source_exists, src, &req.source_id, &req.source_database),
        (target_exists, dst, &req.target_id, &req.target_database),
    ] {
        if exists && engine == Engine::Sqlite {
            let table =
                crate::sqlutil::sql_literal(engine, &serde_json::Value::String(name.clone()))?;
            let sql=format!("SELECT name,sql FROM sqlite_master WHERE tbl_name={table} AND sql IS NOT NULL ORDER BY type,name");
            definitions.extend(
                state
                    .with_read_session(id, db, |s| s.execute(db, &sql, None))?
                    .rows,
            );
        }
    }
    let mut planned = PlannedTable {
        metadata: (source.clone(), target.clone()),
        definitions,
        summary,
        fingerprint: None,
        stage: None,
    };
    let out = &mut planned.summary;
    let Some(source) = source else {
        out.status = "targetOnly".into();
        if mode == SyncMode::Structure && req.allow_destructive {
            out.statements.push(ddl::statement(
                "drop-table",
                format!("DROP TABLE {qualified}"),
                true,
            ));
        }
        return Ok(planned);
    };
    let mut mapped = source.clone();
    for col in &mut mapped.columns {
        col.data_type = type_mapping::map_type(src, dst, &col.data_type)?;
    }
    if !target_exists {
        if state
            .with_session(&req.target_id, |s| {
                s.relation_kind(&req.target_database, &req.target_schema, name)
            })?
            .is_some()
        {
            return Err(AppError::msg("目标端已有同名对象，无法建表"));
        }
        out.status = "missing".into();
        out.statements = ddl::create(state, req, src, dst, &source, &mapped, &qualified)?;
    }
    if mode == SyncMode::Structure {
        if let Some(target) = &target {
            let (mut statements, mut notes) = diff_objects(
                dst,
                (&req.target_database, &req.target_schema),
                &qualified,
                &mapped,
                target,
                req.allow_destructive,
            );
            notes.retain(|n| n != "结构一致，没有要生成的语句");
            ddl::refine_changes(
                state,
                req,
                src,
                dst,
                &mapped,
                target,
                &qualified,
                &mut statements,
                &mut notes,
            )?;
            ddl::other_differences(&mapped, target, &mut notes);
            if !notes.is_empty() || !statements.is_empty() {
                out.status = "different".into();
            }
            out.statements = statements;
            out.notes = notes;
        }
        return Ok(planned);
    }
    let target_columns = target
        .as_ref()
        .map(|t| &t.columns)
        .unwrap_or(&mapped.columns);
    let keys = compatible_keys(&source.columns, target_columns)?;
    for col in &mapped.columns {
        let other = target_columns.iter().find(|c| c.name == col.name).unwrap();
        if !ddl::compatible_type(&col.data_type, &other.data_type) {
            return Err(AppError::msg(format!(
                "列 {} 类型不兼容（{} / {}），请先同步结构",
                col.name, col.data_type, other.data_type
            )));
        }
    }
    if let Some(required) = target_columns.iter().find(|c| {
        !c.nullable
            && !c.auto_increment
            && c.default_value.is_none()
            && !mapped.columns.iter().any(|s| s.name == c.name)
    }) {
        return Err(AppError::msg(format!(
            "目标独有必填列 {} 缺少默认值，请先同步结构",
            required.name
        )));
    }
    let mut stage = Stage::new(state.config_dir())?;
    let mut total = scan(
        state,
        &req.source_id,
        Relation {
            database: &req.source_database,
            schema: &req.source_schema,
            table: name,
            columns: &source.columns,
            canonical_keys: &keys,
        },
        &mut stage,
        Side::Source,
        op,
    )?;
    if target_exists {
        total += scan(
            state,
            &req.target_id,
            Relation {
                database: &req.target_database,
                schema: &req.target_schema,
                table: name,
                columns: target_columns,
                canonical_keys: &keys,
            },
            &mut stage,
            Side::Target,
            op,
        )?;
    }
    let counts = build_plan(
        &mut stage,
        &source.columns,
        target_columns,
        &keys,
        true,
        true,
        dst,
        total,
        op,
        &mut |_, _| {},
    )?;
    let differences = counts.inserted + counts.updated + counts.deleted;
    preflight(
        &mut stage,
        dst,
        req,
        target_columns,
        differences as u64,
        op,
        &mut |_, _| {},
    )?;
    out.inserted = counts.inserted;
    out.updated = counts.updated;
    out.target_only = counts.deleted;
    if target_exists && differences > 0 {
        out.status = "different".into();
    }
    if differences > 0 || !target_exists {
        planned.fingerprint = Some(stage.fingerprint(op)?);
        planned.stage = Some(stage.archive());
    }
    Ok(planned)
}

fn table_names(state: &AppState, id: &str, db: &str, schema: &str) -> AppResult<BTreeSet<String>> {
    Ok(crate::schema::list_tables(state, id, db, schema)?
        .into_iter()
        .collect())
}

pub fn compare(
    state: &AppState,
    mut request: PairRequest,
    mode: SyncMode,
    op: &OperationContext,
) -> AppResult<DatabaseComparison> {
    request.source_table = "scope".into();
    request.target_table = "scope".into();
    reject_same_object(state, &request)?;
    let profiles = (
        profile_of(state, &request.source_id)?,
        profile_of(state, &request.target_id)?,
    );
    let engines = (profiles.0.engine, profiles.1.engine);
    if !engines.0.is_sql() || !engines.1.is_sql() {
        return Err(AppError::msg("按库比对需要关系型数据库"));
    }
    let sources = table_names(
        state,
        &request.source_id,
        &request.source_database,
        &request.source_schema,
    )?;
    let targets = table_names(
        state,
        &request.target_id,
        &request.target_database,
        &request.target_schema,
    )?;
    let names: Vec<_> = sources.union(&targets).collect();
    let mut tables = BTreeMap::new();
    for (idx, name) in names.iter().enumerate() {
        op.checkpoint()?;
        op.report("比对数据表", idx as u64, Some(names.len() as u64), name);
        request.source_table = (*name).clone();
        request.target_table = (*name).clone();
        let planned = plan_table(
            state,
            &request,
            mode,
            engines,
            sources.contains(*name),
            targets.contains(*name),
            op,
        )
        .unwrap_or_else(|e| PlannedTable {
            summary: TableComparison {
                table: (*name).clone(),
                status: "blocked".into(),
                target_exists: targets.contains(*name),
                notes: vec![e.to_string()],
                ..Default::default()
            },
            metadata: (None, None),
            definitions: Vec::new(),
            fingerprint: None,
            stage: None,
        });
        tables.insert((*name).clone(), planned);
    }
    op.checkpoint()?;
    ensure_unchanged_profiles(state, &request, &profiles.0, &profiles.1)?;
    let preview_id = uuid::Uuid::new_v4().to_string();
    let result = DatabaseComparison {
        preview_id: preview_id.clone(),
        tables: tables.values().map(|p| p.summary.clone()).collect(),
    };
    state.sync_previews.lock().unwrap().insert(
        preview_id,
        SavedPreview {
            request,
            mode,
            profiles,
            tables,
        },
    );
    Ok(result)
}

#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RowDifference {
    pub kind: String,
    pub source: Vec<crate::models::FieldValue>,
    pub target: Vec<crate::models::FieldValue>,
}

pub fn page(
    state: &AppState,
    preview_id: &str,
    table: &str,
    page: u32,
) -> AppResult<Vec<RowDifference>> {
    let mut previews = state.sync_previews.lock().unwrap();
    let entry = previews
        .get_mut(preview_id)
        .and_then(|p| p.tables.get_mut(table))
        .ok_or_else(|| AppError::msg("预览已失效，请重新比对"))?;
    let Some(stage) = entry.stage.as_mut() else {
        return Ok(vec![]);
    };
    let (source, target) = &entry.metadata;
    stage.open()?.difference_page(
        i64::from(page.saturating_sub(1)) * 50,
        source
            .as_ref()
            .map(|s| s.columns.as_slice())
            .unwrap_or_default(),
        target
            .as_ref()
            .map(|s| s.columns.as_slice())
            .unwrap_or_default(),
    )
}

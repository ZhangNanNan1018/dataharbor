use super::*;

fn ordered(
    tables: &BTreeMap<String, PlannedTable>,
    selected: &BTreeMap<String, BTreeSet<String>>,
) -> (Vec<String>, Vec<String>) {
    let mut order = Vec::new();
    let mut remaining: BTreeSet<_> = selected.keys().cloned().collect();
    while !remaining.is_empty() {
        let ready: Vec<_> = remaining
            .iter()
            .filter(|name| {
                tables[*name]
                    .summary
                    .dependencies
                    .iter()
                    .all(|p| !remaining.contains(p))
            })
            .cloned()
            .collect();
        if ready.is_empty() {
            break;
        }
        for name in ready {
            remaining.remove(&name);
            order.push(name);
        }
    }
    (order, remaining.into_iter().collect())
}

fn validate_selection(
    plan: &SavedPreview,
    selections: Vec<TableSelection>,
    delete: bool,
) -> AppResult<BTreeMap<String, BTreeSet<String>>> {
    let mut result = BTreeMap::new();
    for item in selections {
        let table = plan
            .tables
            .get(&item.table)
            .ok_or_else(|| AppError::msg("表不在预览中"))?;
        let ids: BTreeSet<_> = item.statement_ids.into_iter().collect();
        let summary = &table.summary;
        for id in &ids {
            let statement = summary
                .statements
                .iter()
                .find(|s| &s.id == id)
                .ok_or_else(|| AppError::msg("语句不在预览中"))?;
            if statement.sql.trim_start().starts_with("--")
                || (statement.warning && !plan.request.allow_destructive)
            {
                return Err(AppError::msg("所选语句不可执行或未启用危险变更"));
            }
        }
        if summary.status == "missing" && ids.len() != summary.statements.len() {
            return Err(AppError::msg("缺失表需要完整建表定义"));
        }
        let rows = plan.mode == SyncMode::Data
            && (summary.inserted + summary.updated > 0 || delete && summary.target_only > 0);
        if summary.status == "blocked"
            || (!rows && ids.is_empty())
            || result.insert(item.table, ids).is_some()
        {
            return Err(AppError::msg("选择包含重复或无可执行变更的表"));
        }
    }
    if result.is_empty() {
        return Err(AppError::msg("请先勾选需要同步的表"));
    }
    Ok(result)
}

// A parent DELETE must not cascade into rows outside the confirmed plan.
fn referencing_tables(
    state: &AppState,
    req: &PairRequest,
    table: &str,
    engine: Engine,
) -> AppResult<Vec<(String, crate::catalogdiff::FkSnap)>> {
    use crate::studio::storage::cell_string;
    let lit = |s: &str| crate::sqlutil::sql_literal(engine, &serde_json::Value::String(s.into()));
    let table_lit = lit(table)?;
    let schema = lit(&req.target_schema)?;
    let sql=match engine {
        Engine::Sqlite=>format!("SELECT 'main',t.name,f.id,f.\"from\",coalesce(f.\"to\",p.name) FROM sqlite_master t JOIN pragma_foreign_key_list(t.name) f LEFT JOIN pragma_table_info({table_lit}) p ON p.pk=f.seq+1 WHERE t.type='table' AND f.\"table\"={table_lit} COLLATE NOCASE ORDER BY t.name,f.id,f.seq"),
        Engine::Mysql|Engine::Mariadb=>format!("SELECT TABLE_SCHEMA,TABLE_NAME,CONSTRAINT_NAME,COLUMN_NAME,REFERENCED_COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE WHERE REFERENCED_TABLE_SCHEMA={} AND REFERENCED_TABLE_NAME={table_lit} ORDER BY TABLE_SCHEMA,TABLE_NAME,CONSTRAINT_NAME,ORDINAL_POSITION",lit(&req.target_database)?),
        Engine::Postgres=>format!("SELECT ns.nspname,t.relname,f.conname,a.attname,b.attname FROM pg_constraint f JOIN pg_class t ON t.oid=f.conrelid JOIN pg_namespace ns ON ns.oid=t.relnamespace JOIN pg_class p ON p.oid=f.confrelid JOIN pg_namespace dest ON dest.oid=p.relnamespace CROSS JOIN LATERAL unnest(f.conkey,f.confkey) WITH ORDINALITY AS k(l,r,pos) JOIN pg_attribute a ON a.attrelid=t.oid AND a.attnum=k.l JOIN pg_attribute b ON b.attrelid=p.oid AND b.attnum=k.r WHERE f.contype='f' AND p.relname={table_lit} AND dest.nspname={schema} ORDER BY f.oid,k.pos"),
        Engine::Mssql=>format!("SELECT OBJECT_SCHEMA_NAME(f.parent_object_id),OBJECT_NAME(f.parent_object_id),f.name,COL_NAME(k.parent_object_id,k.parent_column_id),COL_NAME(k.referenced_object_id,k.referenced_column_id) FROM sys.foreign_keys f JOIN sys.foreign_key_columns k ON k.constraint_object_id=f.object_id WHERE OBJECT_SCHEMA_NAME(f.referenced_object_id)={schema} AND OBJECT_NAME(f.referenced_object_id)={table_lit} ORDER BY f.object_id,k.constraint_column_id"),
        Engine::Oracle|Engine::Dameng=>format!("SELECT c.owner,a.table_name,c.constraint_name,a.column_name,b.column_name FROM all_constraints c JOIN all_cons_columns a ON a.owner=c.owner AND a.constraint_name=c.constraint_name JOIN all_constraints p ON p.owner=c.r_owner AND p.constraint_name=c.r_constraint_name JOIN all_cons_columns b ON b.owner=p.owner AND b.constraint_name=p.constraint_name AND b.position=a.position WHERE c.constraint_type='R' AND p.owner={schema} AND p.table_name={table_lit} ORDER BY c.owner,c.constraint_name,a.position"),
        _=>return Err(AppError::msg("无法核对目标外键引用")),
    };
    let rows = state.with_read_session(&req.target_id, &req.target_database, |s| {
        s.execute(&req.target_database, &sql, None)
    })?;
    if rows.truncated {
        return Err(AppError::msg("外键目录未完整读取"));
    }
    let mut keys = BTreeMap::new();
    for row in &rows.rows {
        let scope = cell_string(row.first());
        let db = if matches!(engine, Engine::Mysql | Engine::Mariadb) {
            &scope
        } else {
            &req.target_database
        };
        let child = qualified_name(engine, db, &scope, &cell_string(row.get(1)))?;
        let key = cell_string(row.get(2));
        let fk = keys
            .entry((child, key.clone()))
            .or_insert_with(|| crate::catalogdiff::FkSnap {
                name: key,
                columns: Vec::new(),
                ref_table: table.into(),
                on_delete: String::new(),
                on_update: String::new(),
                ref_columns: Vec::new(),
            });
        fk.columns.push(cell_string(row.get(3)));
        fk.ref_columns.push(cell_string(row.get(4)));
    }
    Ok(keys
        .into_iter()
        .map(|((child, _), fk)| (child, fk))
        .collect())
}

fn guarded_deletes(
    session: &mut dyn crate::drivers::DbSession,
    req: &PairRequest,
    table: &str,
    changes: &[RowChange],
    refs: &[(String, crate::catalogdiff::FkSnap)],
    op: &OperationContext,
) -> AppResult<usize> {
    use crate::sqlutil::{quote_ident, value_sql};
    let engine = session.engine();
    let columns = session.list_columns(&req.target_database, &req.target_schema, table)?;
    let mut batch = Vec::new();
    for change in changes {
        let mut sql = crate::data::compile_change(
            engine,
            &req.target_database,
            &req.target_schema,
            table,
            &columns,
            change,
        )?
        .ok_or_else(|| AppError::msg("缺少删除语句"))?;
        for (child, fk) in refs {
            let mut predicates = Vec::new();
            for (key, parent_key) in fk.columns.iter().zip(&fk.ref_columns) {
                let col = columns
                    .iter()
                    .find(|c| &c.name == parent_key)
                    .ok_or_else(|| AppError::msg("无法确认外键引用的列，请检查目标依赖"))?;
                let value = change
                    .original
                    .as_ref()
                    .and_then(|fields| fields.iter().find(|f| f.column == col.name))
                    .ok_or_else(|| AppError::msg("缺少引用列的原值"))?;
                predicates.push(format!(
                    "{} = {}",
                    quote_ident(engine, key)?,
                    value_sql(engine, &col.data_type, &value.value)?
                ));
            }
            sql.push_str(&format!(
                " AND NOT EXISTS (SELECT 1 FROM {child} WHERE {})",
                predicates.join(" AND ")
            ));
        }
        batch.push((sql, Some(1)));
    }
    let count = session
        .execute_checked_transaction_with_operation(&req.target_database, &batch, op)
        .map_err(|e| {
            AppError::msg(format!(
                "删除未完成，请检查关联表中的引用和目标行的原值：{e}"
            ))
        })?;
    op.committed(count as u64);
    Ok(count)
}

fn write_rows(
    state: &AppState,
    request: &PairRequest,
    table: &mut PlannedTable,
    deletes: bool,
    out: &mut TableOutcome,
    op: &OperationContext,
) -> AppResult<()> {
    let Some(archive) = table.stage.as_ref() else {
        return Ok(());
    };
    let mut stage = archive.open()?;
    let mut session = state.open_isolated_session(&request.target_id)?;
    if !deletes
        && table.summary.inserted > 0
        && session.engine() == Engine::Mssql
        && session
            .list_columns(&request.target_database, &request.target_schema, &out.table)?
            .iter()
            .any(|c| c.auto_increment)
    {
        let name = qualified_name(
            Engine::Mssql,
            &request.target_database,
            &request.target_schema,
            &out.table,
        )?;
        session.execute(
            &request.target_database,
            &format!("SET IDENTITY_INSERT {name} ON"),
            None,
        )?;
    }
    let refs = if deletes {
        referencing_tables(state, request, &out.table, session.engine())?
    } else {
        Vec::new()
    };
    let mut cursor = if deletes {
        (table.summary.inserted + table.summary.updated) as i64
    } else {
        0
    };
    loop {
        op.checkpoint()?;
        let batch = stage.changes_page(cursor)?;
        if batch.is_empty() {
            break;
        }
        cursor = batch.last().unwrap().0;
        let changes: Vec<_> = batch
            .into_iter()
            .map(|(_, c)| c)
            .filter(|c| (c.kind == "delete") == deletes)
            .collect();
        if changes.is_empty() {
            break;
        }
        let count = changes.len();
        let committed = if refs.is_empty() {
            commit_changes_on_session(
                &mut *session,
                CommitRequest {
                    connection_id: request.target_id.clone(),
                    database: request.target_database.clone(),
                    schema: request.target_schema.clone(),
                    table: table.summary.table.clone(),
                    changes,
                },
                op,
            )?
            .applied
        } else {
            guarded_deletes(&mut *session, request, &out.table, &changes, &refs, op)?
        };
        out.committed_rows += committed;
        if count != committed {
            return Err(AppError::msg("提交行数与预览不符，请重新比对"));
        }
        op.report(
            "写入目标",
            out.committed_rows as u64,
            None,
            &format!("{} 已提交 {} 行", out.table, out.committed_rows),
        );
    }
    Ok(())
}

fn mark_error(out: &mut TableOutcome, message: String) {
    out.status = if out.stages.is_empty() && out.committed_rows == 0 {
        "failed"
    } else {
        "partial"
    }
    .into();
    out.message = message;
}

pub fn apply(
    state: &AppState,
    preview_id: &str,
    selections: Vec<TableSelection>,
    delete: bool,
    op: &OperationContext,
) -> AppResult<Vec<TableOutcome>> {
    // Claim once. A retry always compares current database state first.
    let mut plan = state
        .sync_previews
        .lock()
        .unwrap()
        .remove(preview_id)
        .ok_or_else(|| AppError::msg("预览已使用或过期，请重新比对"))?;
    let selected = validate_selection(&plan, selections, delete)?;
    let mut request = plan.request;
    let (source, target) = plan.profiles;
    ensure_unchanged_profiles(state, &request, &source, &target)?;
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
    let (order, cycles) = ordered(&plan.tables, &selected);
    let mut outcomes: BTreeMap<_, _> = selected
        .keys()
        .map(|name| {
            (
                name.clone(),
                TableOutcome {
                    table: name.clone(),
                    status: "pending".into(),
                    ..Default::default()
                },
            )
        })
        .collect();
    for name in cycles {
        let out = outcomes.get_mut(&name).unwrap();
        out.status = "skipped".into();
        out.message = "所选表包含循环外键依赖，请单独处理关联表".into();
    }
    // Check all selected previews before the first mutation, including row values, not just counts.
    for name in &order {
        op.checkpoint()?;
        let saved = &plan.tables[name];
        let missing: Vec<_> = saved
            .summary
            .dependencies
            .iter()
            .filter(|d| !targets.contains(*d) && !selected.contains_key(*d))
            .cloned()
            .collect();
        if !missing.is_empty() {
            let out = outcomes.get_mut(name).unwrap();
            out.status = "skipped".into();
            out.message = format!("缺少依赖表：{}", missing.join("、"));
            continue;
        }
        request.source_table = name.clone();
        request.target_table = name.clone();
        let latest = plan_table(
            state,
            &request,
            plan.mode,
            (source.engine, target.engine),
            sources.contains(name),
            targets.contains(name),
            op,
        )
        .map_err(|e| AppError::msg(format!("{name} 预览失效，请重新比对：{e}")))?;
        if latest.definitions != saved.definitions
            || latest.metadata != saved.metadata
            || latest.fingerprint != saved.fingerprint
            || latest.summary != saved.summary
        {
            return Err(AppError::msg(format!(
                "{name} 自预览后已有变化，请重新比对"
            )));
        }
    }
    let mut order = order;
    // Create and upsert parent first. Drop and delete child first.
    let mut drops = Vec::new();
    order.retain(|n| {
        if plan.tables[n].summary.status == "targetOnly" {
            drops.push(n.clone());
            false
        } else {
            true
        }
    });
    drops.reverse();
    for name in order.iter().chain(drops.iter()) {
        if outcomes[name].status != "pending" {
            continue;
        }
        let table = &plan.tables[name];
        let is_drop = table.summary.status == "targetOnly";
        let parent_failed = table.summary.dependencies.iter().find(|p| {
            outcomes
                .get(*p)
                .is_some_and(|o| matches!(o.status.as_str(), "failed" | "partial" | "skipped"))
        });
        let child = if is_drop {
            plan.tables
                .iter()
                .find(|(child, t)| {
                    t.summary.target_exists
                        && t.summary.dependencies.contains(name)
                        && !outcomes
                            .get(*child)
                            .is_some_and(|o| o.status == "done" && t.summary.status == "targetOnly")
                })
                .map(|(n, _)| n.clone())
        } else {
            None
        };
        let dependency = if is_drop {
            child
        } else {
            parent_failed.cloned()
        };
        let out = outcomes.get_mut(name).unwrap();
        if op.cancel_requested() || dependency.is_some() {
            out.status = "skipped".into();
            out.message = dependency
                .map(|d| format!("依赖表 {d} 尚未完成"))
                .unwrap_or_else(|| "已取消".into());
            continue;
        }
        let table = plan.tables.get_mut(name).unwrap();
        let result = (|| {
            ensure_unchanged_profiles(state, &request, &source, &target)?;
            if is_drop
                && referencing_tables(state, &request, name, target.engine)?
                    .iter()
                    .any(|(_, fk)| fk.ref_table == *name)
            {
                return Err(AppError::msg("目标中仍有外键引用此表，已跳过删除"));
            }
            let statements: Vec<_> = table
                .summary
                .statements
                .iter()
                .filter(|s| selected[name].contains(&s.id))
                .collect();
            if table.summary.status == "missing"
                && statements.len() > 1
                && matches!(
                    target.engine,
                    Engine::Sqlite | Engine::Postgres | Engine::Mssql
                )
            {
                let sql = statements.iter().map(|s| s.sql.clone()).collect::<Vec<_>>();
                let mut session = state.open_isolated_session(&request.target_id)?;
                op.report("创建目标表", 0, None, name);
                session.execute_transaction_with_operation(&request.target_database, &sql, op)?;
                out.stages.extend(statements.iter().map(|s| s.kind.clone()));
            } else {
                for stmt in statements {
                    op.checkpoint()?;
                    op.report("执行结构变更", 0, None, &format!("{name} · {}", stmt.kind));
                    if stmt.kind == "replace-index" {
                        let mut session = state.open_isolated_session(&request.target_id)?;
                        session.execute_transaction_with_operation(
                            &request.target_database,
                            &crate::sqlutil::split_sql(&stmt.sql),
                            op,
                        )?;
                    } else {
                        state.with_session_operation(
                            &request.target_id,
                            &request.target_database,
                            op,
                            |s| s.execute(&request.target_database, &stmt.sql, None),
                        )?;
                    }
                    out.stages.push(stmt.kind.clone());
                }
            }
            if table.summary.inserted + table.summary.updated > 0 {
                write_rows(state, &request, table, false, out, op)?;
                out.stages.push("写入数据".into());
            }
            Ok::<_, AppError>(())
        })();
        match result {
            Ok(()) => out.status = "done".into(),
            Err(e) => mark_error(out, e.to_string()),
        }
    }
    if delete && plan.mode == SyncMode::Data {
        for name in order.iter().rev() {
            if outcomes[name].status != "done" || plan.tables[name].summary.target_only == 0 {
                continue;
            }
            let child_failed = order.iter().any(|n| {
                plan.tables[n].summary.dependencies.contains(name) && outcomes[n].status != "done"
            });
            let out = outcomes.get_mut(name).unwrap();
            if child_failed || op.cancel_requested() {
                mark_error(out, "子表尚未完成或任务已取消，已停止删除".into());
                continue;
            }
            match write_rows(
                state,
                &request,
                plan.tables.get_mut(name).unwrap(),
                true,
                out,
                op,
            ) {
                Ok(()) => out.stages.push("删除目标多出的行".into()),
                Err(e) => mark_error(out, e.to_string()),
            }
        }
    }
    if outcomes.values().any(|o| o.status != "done") {
        if op.cancel_requested() {
            op.report_result_error(op.cancel_error());
        } else {
            op.report_failure("部分表未完成，请查看逐表执行结果".into());
        }
    }
    Ok(outcomes.into_values().collect())
}

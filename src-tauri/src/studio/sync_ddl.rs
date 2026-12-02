use super::*;
use crate::sqlutil::{quote_ident, sql_literal};
use serde_json::Value;
#[path = "sync_mssql_ddl.rs"]
mod mssql;

pub(super) fn statement(kind: &str, sql: String, warning: bool) -> SyncStatement {
    SyncStatement {
        id: format!("{kind}/{sql}"),
        kind: kind.into(),
        sql,
        warning,
    }
}

pub(super) fn compatible_type(left: &str, right: &str) -> bool {
    fn normalized(value: &str) -> String {
        let value = value
            .to_ascii_lowercase()
            .replace("character varying", "varchar")
            .replace(' ', "");
        match value.as_str() {
            "int" | "int4" => "integer".into(),
            "int8" => "bigint".into(),
            "bool" => "boolean".into(),
            _ => value,
        }
    }
    fn width(value: &str, family: &str) -> Option<u32> {
        let n = value
            .strip_prefix(family)?
            .strip_prefix('(')?
            .strip_suffix(')')?;
        if n == "max" {
            Some(u32::MAX)
        } else {
            n.parse().ok()
        }
    }
    let source = normalized(left);
    let target = normalized(right);
    if source == target {
        return true;
    }
    for family in ["varchar", "nvarchar", "varbinary"] {
        if let (Some(from), Some(to)) = (width(&source, family), width(&target, family)) {
            return from <= to;
        }
    }
    matches!(
        (source.as_str(), target.as_str()),
        ("smallint", "integer" | "bigint") | ("integer", "bigint")
    )
}

pub(super) fn other_differences(source: &ObjectSnap, target: &ObjectSnap, notes: &mut Vec<String>) {
    for source_col in &source.columns {
        if let Some(target_col) = target.columns.iter().find(|c| c.name == source_col.name) {
            let mut properties = Vec::new();
            if source_col.nullable != target_col.nullable {
                properties.push(format!(
                    "可空性 {} → {}",
                    target_col.nullable, source_col.nullable
                ));
            }
            if source_col.primary_key != target_col.primary_key {
                properties.push(format!(
                    "主键 {} → {}",
                    target_col.primary_key, source_col.primary_key
                ));
            }
            if source_col.auto_increment != target_col.auto_increment {
                properties.push(format!(
                    "自增 {} → {}",
                    target_col.auto_increment, source_col.auto_increment
                ));
            }
            if source_col.default_value != target_col.default_value
                && !(source_col.auto_increment && target_col.auto_increment)
            {
                properties.push(format!(
                    "默认值 {} → {}",
                    target_col.default_value.as_deref().unwrap_or("无"),
                    source_col.default_value.as_deref().unwrap_or("无")
                ));
            }
            if !properties.is_empty() {
                notes.push(format!(
                    "{}：{}，需手动调整",
                    source_col.name,
                    properties.join("、")
                ));
            }
        }
    }
    for index in &source.indexes {
        if target
            .indexes
            .iter()
            .any(|i| i.name == index.name && i != index)
        {
            notes.push(format!("索引 {} 的列或唯一性不同", index.name));
        }
    }
    for fk in &target.foreign_keys {
        if !source.foreign_keys.iter().any(|f| {
            f.columns == fk.columns
                && f.ref_table == fk.ref_table
                && f.ref_columns == fk.ref_columns
        }) {
            notes.push(format!("目标存在额外外键 {}", fk.name));
        }
    }
}

fn source_rows(state: &AppState, req: &PairRequest, sql: &str) -> AppResult<Vec<Vec<Value>>> {
    let result = state.with_read_session(&req.source_id, &req.source_database, |s| {
        s.execute(&req.source_database, sql, None)
    })?;
    if result.truncated {
        return Err(AppError::msg("表定义读取不完整"));
    }
    Ok(result.rows)
}

pub(super) fn refine_changes(
    state: &AppState,
    req: &PairRequest,
    src: Engine,
    dst: Engine,
    source: &ObjectSnap,
    target: &ObjectSnap,
    qualified: &str,
    changes: &mut Vec<SyncStatement>,
    notes: &mut Vec<String>,
) -> AppResult<()> {
    let mut keep = Vec::new();
    for mut item in changes.drain(..) {
        if item.kind == "add-column" {
            let col = source
                .columns
                .iter()
                .filter(|c| {
                    !target
                        .columns
                        .iter()
                        .any(|t| t.name.eq_ignore_ascii_case(&c.name))
                })
                .find(|c| {
                    let Ok(name) = quote_ident(dst, &c.name) else {
                        return false;
                    };
                    item.sql
                        .starts_with(&format!("ALTER TABLE {qualified} ADD COLUMN {name} "))
                        || item
                            .sql
                            .starts_with(&format!("ALTER TABLE {qualified} ADD {name} "))
                });
            if let Some(col) = col {
                if col.primary_key || col.auto_increment {
                    notes.push(format!(
                        "新增列 {} 涉及主键或自增定义，需要单独迁移",
                        col.name
                    ));
                    continue;
                }
                if let Some(default) = &col.default_value {
                    if src != dst && crate::sqlutil::exact_numeric_literal(default).is_err() {
                        notes.push(format!("列 {} 的默认表达式需要手动转换", col.name));
                        continue;
                    }
                    if !matches!(src, Engine::Mysql | Engine::Mariadb) {
                        item = statement(
                            "add-column",
                            format!("{} DEFAULT {default};", item.sql.trim_end_matches(';')),
                            false,
                        );
                    }
                }
            }
        }
        keep.push(item);
    }
    *changes = keep;
    if matches!(src, Engine::Mysql | Engine::Mariadb)
        && src == dst
        && changes
            .iter()
            .any(|s| s.kind == "add-column" || s.kind == "modify")
    {
        // COLUMN_DEFAULT in information_schema does not distinguish a literal from an expression.
        // SHOW CREATE includes the actual default, collation, generated and nullability clauses.
        let name = qualified_name(
            src,
            &req.source_database,
            &req.source_schema,
            &req.source_table,
        )?;
        let rows = source_rows(state, req, &format!("SHOW CREATE TABLE {name}"))?;
        let ddl = rows
            .first()
            .and_then(|r| r.get(1))
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::msg("无法读取列定义"))?;
        for stmt in changes
            .iter_mut()
            .filter(|s| s.kind == "add-column" || s.kind == "modify")
        {
            let verb = if stmt.kind == "modify" {
                "MODIFY COLUMN"
            } else {
                "ADD COLUMN"
            };
            let col = source
                .columns
                .iter()
                .find_map(|c| {
                    let quoted = quote_ident(dst, &c.name).ok()?;
                    stmt.sql
                        .starts_with(&format!("ALTER TABLE {qualified} {verb} {quoted} "))
                        .then_some(quoted)
                })
                .ok_or_else(|| AppError::msg("无法定位结构变更的列"))?;
            let def = ddl
                .lines()
                .map(str::trim)
                .find(|line| line.starts_with(&format!("{col} ")))
                .ok_or_else(|| AppError::msg("无法还原源列的完整定义"))?;
            *stmt = statement(
                &stmt.kind,
                format!(
                    "ALTER TABLE {qualified} {verb} {};",
                    def.trim_end_matches(',')
                ),
                stmt.warning,
            );
        }
    }
    if src == Engine::Sqlite && dst == src {
        // pragma_index_info drops expressions, sort order and WHERE. Use the original definition.
        let catalog = |id: &str, db: &str, table: &str| -> AppResult<BTreeMap<String, String>> {
            let lit = sql_literal(src, &Value::String(table.into()))?;
            let sql=format!("SELECT name,sql FROM sqlite_master WHERE type='index' AND tbl_name={lit} AND sql IS NOT NULL ORDER BY name");
            let rows = state.with_read_session(id, db, |s| s.execute(db, &sql, None))?;
            Ok(rows
                .rows
                .into_iter()
                .filter_map(|r| Some((r.first()?.as_str()?.into(), r.get(1)?.as_str()?.into())))
                .collect())
        };
        let from = catalog(&req.source_id, &req.source_database, &req.source_table)?;
        let to = catalog(&req.target_id, &req.target_database, &req.target_table)?;
        changes.retain(|s| s.kind != "add-index");
        for (name, sql) in from {
            match to.get(&name) {
                None => changes.push(statement("add-index", sql, false)),
                Some(target_sql) if target_sql != &sql => {
                    notes.push(format!(
                        "索引 {name} 定义不同。源：{sql}。目标：{target_sql}"
                    ));
                    if req.allow_destructive {
                        let quoted = quote_ident(dst, &name)?;
                        changes.push(statement(
                            "replace-index",
                            format!("DROP INDEX {quoted};\n{sql};"),
                            true,
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

pub(super) fn create(
    state: &AppState,
    req: &PairRequest,
    src: Engine,
    dst: Engine,
    source: &ObjectSnap,
    mapped: &ObjectSnap,
    name: &str,
) -> AppResult<Vec<SyncStatement>> {
    let table = sql_literal(src, &Value::String(req.source_table.clone()))?;
    if src == Engine::Sqlite && dst == src {
        let rows=source_rows(state,req,&format!("SELECT type,sql FROM sqlite_master WHERE tbl_name={table} AND type IN ('table','index') AND sql IS NOT NULL ORDER BY type DESC,name"))?;
        let mut statements = Vec::new();
        for row in rows {
            let sql = row
                .get(1)
                .and_then(Value::as_str)
                .ok_or_else(|| AppError::msg("缺少 SQLite 表定义"))?;
            if sql.to_ascii_uppercase().starts_with("CREATE VIRTUAL") {
                return Err(AppError::msg("虚拟表需要模块专用的建表和迁移脚本"));
            }
            statements.push(statement(
                if row[0] == "table" {
                    "create-table"
                } else {
                    "create-index"
                },
                sql.into(),
                false,
            ));
        }
        if statements.first().is_none_or(|s| s.kind != "create-table") {
            return Err(AppError::msg("找不到源表定义"));
        }
        return Ok(statements);
    }
    if matches!(src, Engine::Mysql | Engine::Mariadb) && src == dst {
        let quoted = qualified_name(
            src,
            &req.source_database,
            &req.source_schema,
            &req.source_table,
        )?;
        let rows = source_rows(state, req, &format!("SHOW CREATE TABLE {quoted}"))?;
        let sql = rows
            .first()
            .and_then(|row| row.get(1))
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::msg("无法读取 SHOW CREATE TABLE"))?;
        // SHOW CREATE uses an unqualified table name. The session selects the target database.
        if !source.foreign_keys.is_empty()
            && sql.contains(&format!("{}.", quote_ident(src, &req.source_database)?))
        {
            return Err(AppError::msg("外键含显式源库引用，请先在目标确认引用关系"));
        }
        return Ok(vec![statement("create-table", sql.into(), false)]);
    }
    if src == Engine::Mssql && dst == src {
        return mssql::create(state, req, source, name);
    }
    if src != dst || !matches!(src, Engine::Postgres) {
        let scope = sql_literal(src, &Value::String(req.source_schema.clone()))?;
        let db = sql_literal(src, &Value::String(req.source_database.clone()))?;
        let obj = qualified_name(
            src,
            &req.source_database,
            &req.source_schema,
            &req.source_table,
        )?;
        let object = sql_literal(src, &Value::String(obj))?;
        let probe=match src {
            Engine::Mysql|Engine::Mariadb=>format!("SELECT CONSTRAINT_NAME FROM information_schema.TABLE_CONSTRAINTS WHERE TABLE_SCHEMA={db} AND TABLE_NAME={table} AND CONSTRAINT_TYPE='CHECK' UNION ALL SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA={db} AND TABLE_NAME={table} AND (EXTRA<>'' OR GENERATION_EXPRESSION<>'')"),
            Engine::Postgres=>format!("SELECT conname FROM pg_constraint WHERE conrelid={object}::regclass AND contype NOT IN ('p','n') UNION ALL SELECT attname FROM pg_attribute WHERE attrelid={object}::regclass AND (attgenerated<>'' OR attidentity<>'') UNION ALL SELECT 'partition' FROM pg_inherits WHERE inhrelid={object}::regclass OR inhparent={object}::regclass"),
            Engine::Mssql=>format!("SELECT name FROM sys.check_constraints WHERE parent_object_id=OBJECT_ID({object}) UNION ALL SELECT name FROM sys.columns WHERE object_id=OBJECT_ID({object}) AND (is_computed=1 OR is_sparse=1 OR is_identity=1)"),
            Engine::Sqlite=>format!("SELECT name FROM sqlite_master WHERE name={table} AND (upper(sql) LIKE '%CHECK%' OR upper(sql) LIKE '%COLLATE%' OR upper(sql) LIKE '%WITHOUT ROWID%' OR upper(sql) LIKE '%GENERATED%' OR upper(sql) LIKE '% STRICT%') UNION ALL SELECT name FROM pragma_table_xinfo({table}) WHERE hidden<>0"),
            Engine::Oracle|Engine::Dameng=>format!("SELECT constraint_name FROM all_constraints WHERE owner={scope} AND table_name={table} AND constraint_type<>'P' UNION ALL SELECT index_name FROM all_indexes WHERE table_owner={scope} AND table_name={table} AND index_name NOT IN (SELECT index_name FROM all_constraints WHERE owner={scope} AND table_name={table} AND constraint_type='P')"),
            _=>return Err(AppError::msg("当前目录不能完整读取建表约束和索引")),
        };
        if !source_rows(state, req, &probe)?.is_empty() {
            return Err(AppError::msg(
                "源表含目标方言无法可靠还原的约束、生成列或存储定义，请先同步原生结构",
            ));
        }
    }
    let cols = |values: &[String]| -> AppResult<String> {
        Ok(values
            .iter()
            .map(|v| quote_ident(dst, v))
            .collect::<AppResult<Vec<_>>>()?
            .join(", "))
    };
    let mut definitions = Vec::new();
    let mut indexes = Vec::new();
    let mut primary = Vec::new();
    let mut sequences = Vec::new();
    for col in &mapped.columns {
        let quoted = quote_ident(dst, &col.name)?;
        let mut def = format!("{quoted} {}", col.data_type);
        if col.auto_increment {
            if src != dst {
                return Err(AppError::msg(format!(
                    "{} 的自增序列不能跨引擎无损映射",
                    col.name
                )));
            }
            if dst != Engine::Postgres {
                return Err(AppError::msg("目标引擎的自增定义需要手动确认"));
            }
            let serial = match col.data_type.as_str() {
                "integer" => "serial",
                "bigint" => "bigserial",
                "smallint" => "smallserial",
                _ => return Err(AppError::msg("自增列类型需要手动确认")),
            };
            def = format!("{quoted} {serial}");
            let src_name = qualified_name(
                src,
                &req.source_database,
                &req.source_schema,
                &req.source_table,
            )?;
            let literal = |s: &str| sql_literal(src, &Value::String(s.into()));
            let seq = format!(
                "pg_get_serial_sequence({},{})",
                literal(&src_name)?,
                literal(&col.name)?
            );
            let info=source_rows(state,req,&format!("SELECT n.nspname,c.relname FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace JOIN pg_sequence s ON s.seqrelid=c.oid WHERE c.oid={seq}::regclass AND s.seqincrement=1 AND NOT s.seqcycle AND s.seqstart=1 AND s.seqmin=1 AND s.seqcache=1 AND s.seqmax=CASE s.seqtypid WHEN 'smallint'::regtype THEN 32767 WHEN 'integer'::regtype THEN 2147483647 ELSE 9223372036854775807 END"))?;
            let metadata = info.first().ok_or_else(|| {
                AppError::msg(format!(
                    "{} 引用独立或自定义序列，需确认目标序列定义",
                    col.name
                ))
            })?;
            let seq_name = qualified_name(
                src,
                &req.source_database,
                metadata[0].as_str().unwrap_or(""),
                metadata[1].as_str().unwrap_or(""),
            )?;
            let data = source_rows(
                state,
                req,
                &format!("SELECT last_value,is_called FROM {seq_name}"),
            )?;
            let row = data
                .first()
                .ok_or_else(|| AppError::msg("无法读取自增序列进度"))?;
            let value = crate::sqlutil::exact_numeric_literal(row[0].as_str().unwrap_or(""))?;
            let called = matches!(row[1].as_str(), Some("t" | "true"));
            sequences.push(statement(
                "set-sequence",
                format!(
                    "SELECT setval(pg_get_serial_sequence({},{}),{value},{called})",
                    literal(name)?,
                    literal(&col.name)?
                ),
                false,
            ));
        }
        if !col.nullable {
            def.push_str(" NOT NULL");
        }
        if let Some(default) = col.default_value.as_ref().filter(|_| !col.auto_increment) {
            if src != dst
                && !(default.parse::<i64>().is_ok() || default.eq_ignore_ascii_case("null"))
            {
                return Err(AppError::msg(format!(
                    "{} 的默认值无法可靠转换：{default}",
                    col.name
                )));
            }
            def.push_str(&format!(" DEFAULT {default}"));
        }
        if col.primary_key {
            primary.push(col.name.clone());
        }
        definitions.push(def);
    }
    if src == Engine::Postgres && dst == src {
        let source_name = qualified_name(
            src,
            &req.source_database,
            &req.source_schema,
            &req.source_table,
        )?;
        let oid = format!(
            "{}::regclass",
            sql_literal(src, &Value::String(source_name))?
        );
        let flags=source_rows(state,req,&format!("SELECT EXISTS(SELECT 1 FROM pg_attribute WHERE attrelid={oid} AND (attgenerated<>'' OR attidentity<>'')) OR EXISTS(SELECT 1 FROM pg_inherits WHERE inhrelid={oid} OR inhparent={oid})"))?;
        if !matches!(
            flags
                .first()
                .and_then(|r| r.first())
                .and_then(Value::as_str),
            Some("f" | "false")
        ) {
            return Err(AppError::msg("标识列、生成列或分区表需要原生建表定义"));
        }
        let sql=format!("SELECT conname, pg_get_constraintdef(c.oid), contype::text, confrelid::regclass::text, r.relname,n.nspname FROM pg_constraint c LEFT JOIN pg_class r ON r.oid=c.confrelid LEFT JOIN pg_namespace n ON n.oid=r.relnamespace WHERE conrelid={oid} AND contype<>'n' ORDER BY conname");
        for row in source_rows(state, req, &sql)? {
            let mut definition = row[1]
                .as_str()
                .ok_or_else(|| AppError::msg("约束定义缺失"))?
                .to_owned();
            if row[2] == "f" {
                if row[5].as_str() != Some(&req.source_schema) {
                    return Err(AppError::msg("外键跨 Schema，请确认目标引用关系"));
                }
                let old = format!("REFERENCES {}(", row[3].as_str().unwrap_or(""));
                let new = format!(
                    "REFERENCES {}(",
                    qualified_name(
                        dst,
                        &req.target_database,
                        &req.target_schema,
                        row[4].as_str().unwrap_or("")
                    )?
                );
                if !definition.contains(&old) {
                    return Err(AppError::msg("无法解析外键引用"));
                }
                definition = definition.replacen(&old, &new, 1);
            }
            definitions.push(format!(
                "CONSTRAINT {} {definition}",
                quote_ident(dst, row[0].as_str().unwrap_or(""))?
            ));
        }
        let query=format!("SELECT i.relname,x.indisunique,pg_get_indexdef(x.indexrelid) FROM pg_index x JOIN pg_class i ON i.oid=x.indexrelid WHERE x.indrelid={oid} AND NOT EXISTS(SELECT 1 FROM pg_constraint c WHERE c.conindid=x.indexrelid AND c.conrelid=x.indrelid) ORDER BY i.relname");
        for row in source_rows(state, req, &query)? {
            let tail = row[2]
                .as_str()
                .and_then(|s| s.split_once(" USING "))
                .ok_or_else(|| AppError::msg("无法解析索引定义"))?
                .1;
            let unique = if matches!(row[1].as_str(), Some("t" | "true")) {
                "UNIQUE "
            } else {
                ""
            };
            indexes.push(statement(
                "create-index",
                format!(
                    "CREATE {unique}INDEX {} ON {name} USING {tail}",
                    quote_ident(dst, row[0].as_str().unwrap_or(""))?
                ),
                false,
            ));
        }
    } else {
        if primary.len() > 1 {
            let schema = sql_literal(src, &Value::String(req.source_schema.clone()))?;
            let object = qualified_name(
                src,
                &req.source_database,
                &req.source_schema,
                &req.source_table,
            )?;
            let object = sql_literal(src, &Value::String(object))?;
            let sql=match src {
                Engine::Mysql|Engine::Mariadb=>format!("SELECT COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE WHERE TABLE_SCHEMA={} AND TABLE_NAME={table} AND CONSTRAINT_NAME='PRIMARY' ORDER BY ORDINAL_POSITION",sql_literal(src,&Value::String(req.source_database.clone()))?),
                Engine::Postgres=>format!("SELECT a.attname FROM pg_constraint c CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY k(col,pos) JOIN pg_attribute a ON a.attrelid=c.conrelid AND a.attnum=k.col WHERE c.conrelid={object}::regclass AND c.contype='p' ORDER BY k.pos"),
                Engine::Sqlite=>format!("SELECT name FROM pragma_table_info({table}) WHERE pk>0 ORDER BY pk"),
                Engine::Mssql=>format!("SELECT COL_NAME(i.object_id,c.column_id) FROM sys.indexes i JOIN sys.index_columns c ON c.object_id=i.object_id AND c.index_id=i.index_id WHERE i.object_id=OBJECT_ID({object}) AND i.is_primary_key=1 ORDER BY c.key_ordinal"),
                Engine::Oracle|Engine::Dameng=>format!("SELECT a.column_name FROM all_constraints c JOIN all_cons_columns a ON a.owner=c.owner AND a.constraint_name=c.constraint_name WHERE c.owner={schema} AND c.table_name={table} AND c.constraint_type='P' ORDER BY a.position"),
                _=>return Err(AppError::msg("无法确认复合主键的列顺序")),
            };
            let ordered: Vec<_> = source_rows(state, req, &sql)?
                .iter()
                .map(|r| crate::studio::storage::cell_string(r.first()))
                .collect();
            if ordered.len() != primary.len()
                || ordered.iter().collect::<BTreeSet<_>>()
                    != primary.iter().collect::<BTreeSet<_>>()
            {
                return Err(AppError::msg("复合主键元数据不完整"));
            }
            primary = ordered;
        }
        if !source.foreign_keys.is_empty() || !source.indexes.is_empty() {
            return Err(AppError::msg(
                "无法从当前目录无损转换索引或外键定义，请先在目标创建该表",
            ));
        }
        if !primary.is_empty() {
            definitions.push(format!("PRIMARY KEY ({})", cols(&primary)?));
        }
    }
    let mut result = vec![statement(
        "create-table",
        format!("CREATE TABLE {name} (\n  {}\n)", definitions.join(",\n  ")),
        false,
    )];
    result.extend(indexes);
    result.extend(sequences);
    Ok(result)
}

use super::*;
use crate::studio::storage::cell_string;

pub(super) fn create(
    state: &AppState,
    req: &PairRequest,
    source: &ObjectSnap,
    target: &str,
) -> AppResult<Vec<SyncStatement>> {
    let engine = Engine::Mssql;
    let source_name = qualified_name(
        engine,
        &req.source_database,
        &req.source_schema,
        &req.source_table,
    )?;
    let oid = format!(
        "OBJECT_ID({})",
        sql_literal(engine, &Value::String(source_name))?
    );
    let object = source_rows(
        state,
        req,
        &format!("SELECT temporal_type,is_memory_optimized FROM sys.tables WHERE object_id={oid}"),
    )?;
    if object.first().is_none_or(|r| {
        cell_string(r.first()) != "0" || !matches!(cell_string(r.get(1)).as_str(), "0" | "false")
    }) {
        return Err(AppError::msg("时态表或内存优化表需要专用建表脚本"));
    }
    let columns=source_rows(state,req,&format!("SELECT c.name,c.is_computed,c.collation_name,CONVERT(varchar(64), i.seed_value),CONVERT(varchar(64),i.increment_value),c.is_sparse,TYPE_NAME(c.user_type_id) FROM sys.columns c LEFT JOIN sys.identity_columns i ON i.object_id=c.object_id AND i.column_id=c.column_id WHERE c.object_id={oid} ORDER BY c.column_id"))?;
    let mut defs = Vec::new();
    for (i, row) in columns.iter().enumerate() {
        let col = source
            .columns
            .get(i)
            .filter(|c| Some(c.name.as_str()) == row[0].as_str())
            .ok_or_else(|| AppError::msg("列目录不一致"))?;
        if [1, 5]
            .iter()
            .any(|&n| !matches!(cell_string(row.get(n)).as_str(), "0" | "false"))
            || matches!(row[6].as_str(), Some("timestamp" | "rowversion"))
        {
            return Err(AppError::msg(format!(
                "列 {} 的计算、稀疏或版本定义需要单独迁移",
                col.name
            )));
        }
        let mut def = format!("{} {}", quote_ident(engine, &col.name)?, col.data_type);
        if let Some(collation) = row[2].as_str() {
            def.push_str(&format!(" COLLATE {}", quote_ident(engine, collation)?));
        }
        if col.auto_increment {
            let seed = crate::sqlutil::exact_numeric_literal(&cell_string(row.get(3)))?;
            let step = crate::sqlutil::exact_numeric_literal(&cell_string(row.get(4)))?;
            def.push_str(&format!(" IDENTITY({seed},{step})"));
        }
        def.push_str(if col.nullable { " NULL" } else { " NOT NULL" });
        if let Some(value) = &col.default_value {
            def.push_str(&format!(" DEFAULT {value}"));
        }
        defs.push(def);
    }
    if defs.len() != source.columns.len() {
        return Err(AppError::msg("无法完整读取表定义"));
    }
    for row in source_rows(state,req,&format!("SELECT name,definition FROM sys.check_constraints WHERE parent_object_id={oid} ORDER BY name"))? {
        defs.push(format!("CONSTRAINT {} CHECK {}",quote_ident(engine,&cell_string(row.first()))?,cell_string(row.get(1))));
    }
    let mut indexes = Vec::new();
    let sql=format!("SELECT i.name,i.type_desc,i.is_primary_key,i.is_unique_constraint,i.is_unique,i.filter_definition,
        (SELECT STRING_AGG(CONVERT(nvarchar(max),QUOTENAME(c.name) + CASE WHEN ic.is_descending_key=1 THEN ' DESC' ELSE ' ASC' END),', ') WITHIN GROUP(ORDER BY ic.key_ordinal)
         FROM sys.index_columns ic JOIN sys.columns c ON c.object_id=ic.object_id AND c.column_id=ic.column_id WHERE ic.object_id=i.object_id AND ic.index_id=i.index_id AND ic.key_ordinal>0),
        (SELECT STRING_AGG(CONVERT(nvarchar(max),QUOTENAME(c.name)),', ') WITHIN GROUP(ORDER BY ic.index_column_id)
         FROM sys.index_columns ic JOIN sys.columns c ON c.object_id=ic.object_id AND c.column_id=ic.column_id WHERE ic.object_id=i.object_id AND ic.index_id=i.index_id AND ic.is_included_column=1)
        FROM sys.indexes i WHERE object_id={oid} AND index_id>0 AND is_hypothetical=0 ORDER BY index_id");
    for row in source_rows(state, req, &sql)? {
        let name = quote_ident(engine, &cell_string(row.first()))?;
        let cluster = row[1].as_str().unwrap_or("");
        if !matches!(cluster, "CLUSTERED" | "NONCLUSTERED") {
            return Err(AppError::msg(format!(
                "索引 {name} 的类型 {cluster} 需要手动迁移"
            )));
        }
        let cols = row[6]
            .as_str()
            .ok_or_else(|| AppError::msg("无法读取索引键"))?;
        let yes = |n| matches!(cell_string(row.get(n)).as_str(), "1" | "true");
        if yes(2) || yes(3) {
            let kind = if yes(2) { "PRIMARY KEY" } else { "UNIQUE" };
            defs.push(format!("CONSTRAINT {name} {kind} {cluster} ({cols})"));
        } else {
            let unique = if yes(4) { "UNIQUE " } else { "" };
            let mut sql = format!("CREATE {unique}{cluster} INDEX {name} ON {target} ({cols})");
            if let Some(include) = row[7].as_str() {
                sql.push_str(&format!(" INCLUDE ({include})"));
            }
            if let Some(filter) = row[5].as_str() {
                sql.push_str(&format!(" WHERE {filter}"));
            }
            indexes.push(statement("create-index", sql, false));
        }
    }
    let sql=format!("SELECT fk.name,OBJECT_SCHEMA_NAME(fk.referenced_object_id),OBJECT_NAME(fk.referenced_object_id),
        STRING_AGG(CONVERT(nvarchar(max),QUOTENAME(COL_NAME(k.parent_object_id,k.parent_column_id))),', ') WITHIN GROUP(ORDER BY k.constraint_column_id),
        STRING_AGG(CONVERT(nvarchar(max),QUOTENAME(COL_NAME(k.referenced_object_id,k.referenced_column_id))),', ') WITHIN GROUP(ORDER BY k.constraint_column_id),
        fk.delete_referential_action_desc,fk.update_referential_action_desc FROM sys.foreign_keys fk JOIN sys.foreign_key_columns k ON k.constraint_object_id=fk.object_id WHERE fk.parent_object_id={oid}
        GROUP BY fk.name,fk.referenced_object_id,fk.delete_referential_action_desc,fk.update_referential_action_desc ORDER BY fk.name");
    for row in source_rows(state, req, &sql)? {
        if row[1].as_str() != Some(&req.source_schema) {
            return Err(AppError::msg("跨 Schema 外键需要确认目标引用"));
        }
        let parent = qualified_name(
            engine,
            &req.target_database,
            &req.target_schema,
            &cell_string(row.get(2)),
        )?;
        defs.push(format!(
            "CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {parent} ({}) ON DELETE {} ON UPDATE {}",
            quote_ident(engine, &cell_string(row.first()))?,
            cell_string(row.get(3)),
            cell_string(row.get(4)),
            cell_string(row.get(5)).replace('_', " "),
            cell_string(row.get(6)).replace('_', " ")
        ));
    }
    let mut statements = vec![statement(
        "create-table",
        format!("CREATE TABLE {target} (\n  {}\n)", defs.join(",\n  ")),
        false,
    )];
    statements.extend(indexes);
    Ok(statements)
}

import { Alert, Button, Checkbox, Pagination, Select, Space, Switch, Table } from "antd";
import { useContext, useEffect, useRef, useState, type ReactNode } from "react";
import { api, errorText } from "../../api";
import { usesSchema } from "../../engines";
import type { DatabaseComparison, RowDifference, SyncMode, TableComparison, TableOutcome } from "../../generated/contracts";
import { OperationOwnerContext, useLongOperation, useOperationStore } from "../../operations";
import { TaskProgress } from "../TaskProgress";
import { ConnFields, objectLabel, useDestructiveConfirm, useOperation, useProfiles } from "./shared";

const labels: Record<string, string> = { missing: "目标缺表", different: "有差异", equal: "一致", blocked: "无法同步", targetOnly: "仅目标存在" };
const outcomeLabels: Record<string, string> = { done: "已完成", failed: "失败", partial: "部分完成", skipped: "已跳过" };
const actions: Record<string, string> = { "create-table": "建表", "create-index": "创建索引", "replace-index": "重建索引", "set-sequence": "设置自增序列", "drop-table": "删除表", "drop-column": "删除列", "add-column": "新增列", modify: "修改类型", "add-index": "新增索引", "drop-index": "删除索引", "add-fk": "新增外键" };
const empty = { id: "", database: "", schema: "" };
type Selection = Map<string, string[]>;

function safeSelection(row: TableComparison, deleteMissing: boolean): string[] | undefined {
  const ids = row.statements.filter(s => !s.warning && !s.sql.trimStart().startsWith("--")).map(s => s.id);
  if (ids.length || row.inserted || row.updated || (deleteMissing && row.targetOnly)) return ids;
}

function recordValues(change: RowDifference, showSource: boolean) {
  const before = new Map(change.target.map(f => [f.column, f.value]));
  const after = new Map(change.source.map(f => [f.column, f.value]));
  const values = showSource ? after : before;
  if (!values.size) return "—";
  const columns = new Set([...after.keys(), ...before.keys()]);
  return [...columns].map(column => {
    const changed = change.kind === "update" && after.has(column) && before.has(column) &&
      JSON.stringify(after.get(column)) !== JSON.stringify(before.get(column));
    const value = values.has(column) ? JSON.stringify(values.get(column)) : "—";
    return <div key={column}>
      <span className="text-[var(--xb-muted)]">{column} = </span>
      {changed ? <strong>{value}</strong> : value}
    </div>;
  });
}

function RecordDifferences({ previewId, row }: { previewId: string; row: TableComparison }) {
  const [page, setPage] = useState(1);
  const [records, setRecords] = useState<RowDifference[]>([]);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(true);
  useEffect(() => {
    let active = true;
    setRecords([]); setLoading(true); setError("");
    void api.databaseDiffPage(previewId, row.table, page).then(data => { if (active) setRecords(data); })
      .catch(e => { if (active) setError(errorText(e)); }).finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, [previewId, row.table, page]);
  return <>
    {error && <Alert type="error" message={error} />}
    <Table size="small" loading={loading} pagination={false} dataSource={records.map((record, key) => ({ ...record, key }))} columns={[
      { title: "差异", dataIndex: "kind", render: (k: string) => ({ insert: "新增", update: "更新", delete: "仅目标有" })[k] },
      { title: "源记录", render: (_, r) => <div className="whitespace-pre-wrap break-all font-mono">{recordValues(r, true)}</div> },
      { title: "目标记录", render: (_, r) => <div className="whitespace-pre-wrap break-all font-mono">{recordValues(r, false)}</div> },
    ]} />
    <Pagination size="small" hideOnSinglePage current={page} pageSize={50} showSizeChanger={false} total={row.inserted + row.updated + row.targetOnly} onChange={setPage} />
  </>;
}

export function DatabaseSync({ mode, manual }: { mode: SyncMode; manual: ReactNode }) {
  const [manualMode, setManualMode] = useState(false);
  const [source, setSource] = useState(empty);
  const [target, setTarget] = useState(empty);
  const [danger, setDanger] = useState(false);
  const [deleteMissing, setDeleteMissing] = useState(false);
  const [preview, setPreview] = useState<DatabaseComparison | null>(null);
  const [results, setResults] = useState<TableOutcome[]>([]);
  const [selected, setSelected] = useState<Selection>(new Map());
  const [filter, setFilter] = useState("changes");
  const { busy, run } = useOperation();
  const task = useLongOperation();
  const ownerId = useContext(OperationOwnerContext);
  const manualBusy = useOperationStore(s => s.active.some(task => task.ownerId === ownerId));
  const confirm = useDestructiveConfirm();
  const profiles = useProfiles();
  const alive = useRef(true);
  const previewId = useRef("");
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      if (previewId.current) void api.releaseSyncPreview(previewId.current).catch(() => {});
    };
  }, []);

  function clearPreview() {
    if (previewId.current) void api.releaseSyncPreview(previewId.current).catch(() => {});
    previewId.current = "";
    setPreview(null); setSelected(new Map()); setResults([]);
  }
  function chooseAll(rows: TableComparison[], remove: boolean) {
    setSelected(current => {
      const next = new Map(current);
      for (const row of rows) {
        if (remove) next.delete(row.table);
        else {
          const ids = safeSelection(row, deleteMissing);
          if (ids && !next.has(row.table)) next.set(row.table, ids);
        }
      }
      return next;
    });
  }
  function explicitSelection(row: TableComparison) {
    const normal = safeSelection(row, deleteMissing);
    if (normal || !danger) return normal;
    const ids = row.statements.filter(s => !s.sql.trimStart().startsWith("--")).map(s => s.id);
    return ids.length ? ids : undefined;
  }
  function toggleTable(row: TableComparison, checked: boolean) {
    setSelected(current => {
      const next = new Map(current);
      const ids = explicitSelection(row);
      if (checked && ids) next.set(row.table, ids); else next.delete(row.table);
      return next;
    });
  }
  const data = mode === "data";
  const withTable = (scope: typeof empty) => ({ ...scope, table: "" });
  const ready = [source, target].every(s => s.id && s.database && (!usesSchema(profiles.find(p => p.id === s.id)?.engine) || s.schema));
  function compare() {
    void run("compare", async () => {
      clearPreview();
      const result = await task.execute("按库比对", id => api.compareDatabase({ source, target, allowDestructive: danger }, mode, id));
      if (!alive.current) { await api.releaseSyncPreview(result.previewId); return; }
      previewId.current = result.previewId;
      setPreview(result); chooseAll(result.tables, false); setFilter("changes");
    });
  }
  function apply() {
    if (!preview) return;
    void run("apply", async () => {
      const rows = preview.tables.filter(r => selected.has(r.table));
      const sum = (key: "inserted" | "updated" | "targetOnly") => rows.reduce((n, r) => n + r[key], 0);
      const counts = data ? `建表 ${rows.filter(r => r.status === "missing").length} 张，插入 ${sum("inserted")} 行，更新 ${sum("updated")} 行，删除 ${deleteMissing ? sum("targetOnly") : 0} 行` : rows.flatMap(r => r.statements.filter(s => selected.get(r.table)?.includes(s.id)).map(s => r.table + " · " + (actions[s.kind] ?? s.kind))).join("\n");
      const details = `目标：${objectLabel(withTable(target), profiles)}\n已选 ${rows.length} 张表：${rows.map(r => r.table).join("、")}\n${counts}`;
      if (!await confirm("执行所选同步", details)) return;
      const selections = rows.map(r => ({ table: r.table, statementIds: selected.get(r.table)! }));
      try { setResults(await task.execute("执行按库同步", id => api.applyDatabaseSync(preview.previewId, selections, deleteMissing, id))); }
      finally { previewId.current = ""; setPreview(null); setSelected(new Map()); void api.releaseSyncPreview(preview.previewId).catch(() => {}); }
    });
  }
  function toggleDeletes(on: boolean) {
    setDeleteMissing(on);
    if (!preview) return;
    setSelected(current => {
      const next = new Map(current);
      for (const r of preview.tables) {
        if (r.targetOnly && !r.inserted && !r.updated && r.status === "different") {
          if (on) next.set(r.table, []); else next.delete(r.table);
        }
      }
      return next;
    });
  }
  const rows = preview?.tables ?? [];
  const existing = new Set(rows.filter(r => r.targetExists).map(r => r.table));
  const missingParents = rows.filter(r => selected.has(r.table)).flatMap(r => {
    const missing = r.dependencies.filter(name => !existing.has(name) && !selected.has(name));
    return missing.length ? [r.table + " 需要 " + missing.join("、")] : [];
  });
  const visible = rows.filter(r => filter === "all" || (filter === "changes" ? r.status !== "equal" : r.status === filter));
  return <div className="xb-panel space-y-3 overflow-auto p-3">
    <Button size="small" disabled={!!busy || (manualMode && manualBusy)} onClick={() => { clearPreview(); setManualMode(!manualMode); }}>{manualMode ? "返回按库比对" : "手动选择表"}</Button>
    {manualMode ? manual : <>
      <div><div>源</div><ConnFields {...source} legend="源" applySeed disabled={!!busy} onChange={p => { clearPreview(); setSource(s => ({ id: p.id ?? s.id, database: p.database ?? s.database, schema: p.schema ?? s.schema })); }} /></div>
      <div><div>目标</div><ConnFields {...target} legend="目标" disabled={!!busy} onChange={p => { clearPreview(); setTarget(s => ({ id: p.id ?? s.id, database: p.database ?? s.database, schema: p.schema ?? s.schema })); }} /></div>
      <Space wrap>
        {data ? <label><Switch size="small" checked={deleteMissing} disabled={!!busy} onChange={toggleDeletes} /> 删除目标多出的行</label>
          : <label><Switch size="small" checked={danger} disabled={!!busy} onChange={on => { clearPreview(); setDanger(on); }} /> 允许危险结构变更</label>}
        <Button disabled={!ready || !!busy} loading={busy === "compare"} onClick={compare}>{preview ? "重新比对" : "开始比对"}</Button>
        <Button type="primary" disabled={!selected.size || !!busy || missingParents.length > 0} loading={busy === "apply"} onClick={apply}>同步所选表（{selected.size}）</Button>
      </Space>
      <TaskProgress task={task} />
      {missingParents.length > 0 && <Alert type="warning" showIcon message="所选表缺少依赖" description={missingParents.join("；")} />}
      {preview && <>
        <Space wrap>
          <Select aria-label="筛选比对结果" value={filter} onChange={setFilter} options={[
            { value: "changes", label: "显示差异" }, { value: "all", label: "全部表" },
            ...Object.entries(labels).map(([value, label]) => ({ value, label: label + "（" + rows.filter(r => r.status === value).length + "）" })),
          ]} />
          <Button size="small" disabled={!!busy} onClick={() => chooseAll(visible, false)}>全选当前结果</Button>
          <Button size="small" disabled={!!busy} onClick={() => chooseAll(visible, true)}>取消全选</Button>
        </Space>
        <Table size="small" rowKey="table" dataSource={visible} pagination={{ defaultPageSize: 20, hideOnSinglePage: true }}
          locale={{ emptyText: rows.length && rows.every(r => r.status === "equal") ? "两边的表均一致" : "没有符合条件的表" }}
          expandable={{ expandedRowRender: r => <div className="space-y-2">
            {r.notes.map((n, i) => <div key={i}>{n}</div>)}
            {r.statements.map(stmt => <div key={stmt.id}>
              {r.status !== "missing" && <Checkbox disabled={!!busy || stmt.sql.trimStart().startsWith("--") || (stmt.warning && !danger)} checked={selected.get(r.table)?.includes(stmt.id) ?? false}
                onChange={e => setSelected(current => {
                  const next = new Map(current); const ids = (next.get(r.table) ?? []).filter(id => id !== stmt.id);
                  if (e.target.checked) ids.push(stmt.id);
                  if (ids.length) next.set(r.table, ids); else next.delete(r.table);
                  return next;
                })}>{actions[stmt.kind] ?? stmt.kind}</Checkbox>}
              <pre className="whitespace-pre-wrap break-all">{stmt.sql}</pre>
            </div>)}
            {data && r.inserted + r.updated + r.targetOnly > 0 && <RecordDifferences previewId={preview.previewId} row={r} />}
          </div>, rowExpandable: r => !!(r.notes.length || r.statements.length || r.inserted + r.updated + r.targetOnly) }}
          columns={[
            { title: "同步", width: 56, render: (_, r) => <Checkbox aria-label={"同步 " + r.table} checked={selected.has(r.table)} disabled={!!busy || (!selected.has(r.table) && !explicitSelection(r))} onChange={e => toggleTable(r, e.target.checked)} /> },
            { title: "表名", dataIndex: "table" },
            { title: "状态", render: (_, r) => r.status === "missing" ? (data ? "建表并同步数据" : "建表") : labels[r.status] },
            { title: "差异", render: (_, r) => r.status === "blocked" ? r.notes.join("；") : r.status === "equal" ? "—" : data && r.status !== "targetOnly" ? `新增 ${r.inserted} · 更新 ${r.updated} · 仅目标有 ${r.targetOnly}` : r.statements.length ? `${r.statements.length} 条结构变更` : r.notes[0] || "保留目标表" },
          ]} />
      </>}
      {results.length > 0 && <Table size="small" rowKey="table" dataSource={results} pagination={{ hideOnSinglePage: true }} columns={[
        { title: "表名", dataIndex: "table" }, { title: "执行结果", render: (_, r) => outcomeLabels[r.status] },
        { title: "已完成阶段", render: (_, r) => r.stages.map(s => actions[s] ?? s).join("、") || "—" },
        { title: "已提交行", dataIndex: "committedRows" }, { title: "说明", dataIndex: "message" },
      ]} />}
    </>}
  </div>;
}


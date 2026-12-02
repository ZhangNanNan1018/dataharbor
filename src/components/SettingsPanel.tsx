import { Alert, Radio } from "antd";
import { useEffect, useState } from "react";
import { api, errorText } from "../api";
import type { ClosePreference } from "../generated/contracts";

export function SettingsPanel() {
  const [preference, setPreference] = useState<ClosePreference | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");

  useEffect(() => {
    let active = true;
    void api.closePreference().then(
      value => { if (active) setPreference(value); },
      cause => { if (active) setError(errorText(cause)); },
    );
    return () => { active = false; };
  }, []);

  async function save(keepAlive: boolean) {
    setSaving(true);
    setError("");
    try {
      setPreference(await api.saveClosePreference(keepAlive));
    } catch (cause) {
      setError(errorText(cause));
    } finally {
      setSaving(false);
    }
  }

  return (
    <section className="xb-panel space-y-3 overflow-auto p-4">
      <h2 id="close-preference" className="text-sm font-semibold">关闭主窗口时</h2>
      <Radio.Group aria-labelledby="close-preference" value={preference?.keepAlive}
        disabled={!preference || saving} onChange={event => void save(event.target.value)}>
        <Radio value={false}>直接关闭</Radio>
        <Radio value={true} disabled={!preference?.trayAvailable}>最小化到托盘</Radio>
      </Radio.Group>
      {preference && !preference.trayAvailable && (
        <p className="text-[var(--xb-muted)]">系统托盘不可用，关闭窗口将退出客户端。</p>
      )}
      {error && <Alert type="error" showIcon message={error} />}
    </section>
  );
}

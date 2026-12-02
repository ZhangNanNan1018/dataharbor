import { Modal, Typography } from "antd";
import { useConnectionStore } from "../stores/useConnectionStore";
import { useUiStore } from "../stores/useUiStore";
import { Logo } from "./Logo";

export function AboutDialog() {
  const open = useUiStore((state) => state.aboutOpen);
  const setOpen = useUiStore((state) => state.setAboutOpen);
  const info = useConnectionStore((state) => state.info);
  return (
    <Modal title="关于 DataHarbor" open={open} footer={null} onCancel={() => setOpen(false)}>
      <div className="mb-3 flex items-center gap-3">
        <Logo size={36} />
        {info && <span>版本 {info.version}</span>}
      </div>
      <Typography.Paragraph>
        DataHarbor 是一款独立的跨平台数据库客户端，可用于管理数据库连接、编写 SQL，以及同步表结构和数据。
      </Typography.Paragraph>
      <Typography.Text type="secondary">许可证：MIT</Typography.Text>
    </Modal>
  );
}

import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { api } from "../../src/api";
import { SettingsPanel } from "../../src/components/SettingsPanel";

afterEach(() => vi.restoreAllMocks());

it("保存失败时保留已保存的选择，并允许重试", async () => {
  vi.spyOn(api, "closePreference").mockResolvedValue({ keepAlive: false, trayAvailable: true });
  const save = vi.spyOn(api, "saveClosePreference")
    .mockRejectedValueOnce(new Error("写入失败"))
    .mockResolvedValueOnce({ keepAlive: true, trayAvailable: true });
  render(<SettingsPanel />);
  const exit = screen.getByRole("radio", { name: "直接关闭" });
  const tray = screen.getByRole("radio", { name: "最小化到托盘" });
  await waitFor(() => expect(exit).toBeChecked());
  fireEvent.click(tray);
  expect(await screen.findByText("写入失败")).toBeVisible();
  expect(exit).toBeChecked();
  fireEvent.click(tray);
  await waitFor(() => expect(tray).toBeChecked());
  expect(save).toHaveBeenCalledWith(true);
  expect(screen.queryByText("写入失败")).toBeNull();
});

it("没有系统托盘时提示原因并禁用托盘选项", async () => {
  vi.spyOn(api, "closePreference").mockResolvedValue({ keepAlive: false, trayAvailable: false });
  render(<SettingsPanel />);
  expect(await screen.findByText(/系统托盘不可用/)).toBeVisible();
  expect(screen.getByRole("radio", { name: "直接关闭" })).toBeChecked();
  expect(screen.getByRole("radio", { name: "最小化到托盘" })).toBeDisabled();
});

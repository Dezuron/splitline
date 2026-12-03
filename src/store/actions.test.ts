import { beforeEach, describe, expect, it, vi } from "vitest";
import type { AppStatus, ConfigView } from "../types";
import { benchRunning, busy, status, whatsNew, wizardDismissed } from "./state";

const { invokeMock, listenMock, openMock, confirmMock, toastMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  listenMock: vi.fn(),
  openMock: vi.fn(),
  confirmMock: vi.fn(),
  toastMock: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: openMock }));
vi.mock("../lib/confirm", () => ({ confirmAction: confirmMock }));
vi.mock("../lib/toast", () => ({ toast: toastMock }));

import {
  applyTheme,
  checkUpdate,
  chooseRuntimeFolder,
  dismissWhatsNew,
  readCachedTheme,
  toggleAutostart,
} from "./actions";

const statusFixture: AppStatus = {
  app_version: "1.2.0",
  strategies: [],
  generated: [],
  current_strategy: "auto-87",
  running: true,
  installed_version: "1.10.4",
  runtime_valid: true,
};

const configFixture: ConfigView = {
  autostart: true,
  check_updates: true,
  check_app_updates: true,
  flashscore_bypass: true,
  game_filter: "disabled",
  youtube_ws: "ws-disorder",
  youtube_ws_supported: true,
  runtime_version: "1.10.4",
  runtime_path: "C:\\old\\path",
  theme: "dark",
  bench_budget: 100,
  bench_auto_apply: true,
  tgws: {
    autostart: true,
    host: "127.0.0.1",
    port: 1443,
    secret: "00112233445566778899aabbccddeeff",
    installed_version: "",
  },
  xray: {
    subscription_url: "",
    selected: 0,
    socks_port: 17808,
    http_port: 17809,
    autostart: false,
    proxy_sites: [],
    system_proxy: false,
    installed_version: "",
    bases_updated_at: 0,
    auto_switch: false,
  },
};

describe("themes", () => {
  it("applies the two themes and maps legacy ids", () => {
    applyTheme("satellite");
    expect(document.documentElement.dataset.theme).toBe("satellite");
    expect(document.documentElement.classList.contains("dark")).toBe(true);

    applyTheme("carmine");
    expect(document.documentElement.dataset.theme).toBe("carmine");
    // An unknown id (for example the removed graphite theme) falls back.
    applyTheme("graphite");
    expect(document.documentElement.dataset.theme).toBe("satellite");
    expect(document.documentElement.classList.contains("dark")).toBe(true);

    // Legacy ids are mapped to the themes that replaced them.
    applyTheme("light");
    expect(document.documentElement.dataset.theme).toBe("carmine");
    applyTheme("dark");
    expect(document.documentElement.dataset.theme).toBe("satellite");
    applyTheme("gray");
    expect(document.documentElement.dataset.theme).toBe("satellite");
    applyTheme("stencil");
    expect(document.documentElement.dataset.theme).toBe("carmine");
  });

  it("caches the applied theme for the next cold start", () => {
    applyTheme("carmine");
    expect(readCachedTheme()).toBe("carmine");
    // `main.ts` reads this before mounting: the cached value must be usable.
    expect(localStorage.getItem("splitline.theme")).toBe("carmine");

    applyTheme("satellite");
    expect(readCachedTheme()).toBe("satellite");

    localStorage.setItem("splitline.theme", "light");
    expect(readCachedTheme()).toBe("carmine");

    localStorage.removeItem("splitline.theme");
    expect(readCachedTheme()).toBeUndefined();
  });
});

describe("folder selection", () => {
  beforeEach(() => {
    status.value = statusFixture;
    busy.value = false;
    benchRunning.value = false;
    wizardDismissed.value = true;
    whatsNew.value = null;
    invokeMock.mockReset();
    openMock.mockReset();
    confirmMock.mockReset();
    toastMock.mockReset();

    invokeMock.mockImplementation(async (command: string) => {
      if (command === "get_state") return { ...statusFixture, running: false };
      if (command === "get_config") return configFixture;
      return null;
    });
  });

  it("stops a running bypass before changing the folder", async () => {
    confirmMock.mockResolvedValue({ ok: true });
    openMock.mockResolvedValue("C:\\new\\path");
    invokeMock.mockImplementation(async (command: string, args?: { path?: string }) => {
      if (command === "get_state") return { ...statusFixture, running: false };
      if (command === "get_config") return configFixture;
      if (command === "set_runtime_path") return args?.path;
      return null;
    });

    await expect(chooseRuntimeFolder()).resolves.toBe(true);

    expect(invokeMock).toHaveBeenCalledWith("stop");
    expect(invokeMock).toHaveBeenCalledWith("set_runtime_path", { path: "C:\\new\\path" });
    expect(toastMock).toHaveBeenCalledWith("info", "Папка flowseal-zapret: C:\\new\\path");
  });

  it("does not stop anything when the user cancels", async () => {
    confirmMock.mockResolvedValue({ ok: false });

    await expect(chooseRuntimeFolder()).resolves.toBe(false);
    expect(invokeMock).not.toHaveBeenCalledWith("stop");
  });

  it("acknowledges What's new and clears it", async () => {
    whatsNew.value = { version: "1.3.0", notes: "- test", url: "https://example" };

    await dismissWhatsNew();

    expect(invokeMock).toHaveBeenCalledWith("dismiss_whats_new");
    expect(whatsNew.value).toBeNull();
  });

  it("reports no flowseal-zapret update only for a manual check", async () => {
    invokeMock.mockResolvedValue({
      installed: "1.10.4",
      latest: "1.10.4",
      update_available: false,
      changelog: "",
      download_size: 0,
    });

    await checkUpdate(false);
    expect(toastMock).toHaveBeenCalledWith("info", "Обновлений flowseal-zapret нет.");

    toastMock.mockReset();
    await checkUpdate(true);
    expect(toastMock).not.toHaveBeenCalled();
  });
});

describe("autostart", () => {
  beforeEach(() => {
    status.value = statusFixture;
    invokeMock.mockReset();
    toastMock.mockReset();
  });

  function mockAutostart(result: { mode: string; warning: string | null }) {
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "get_state") return statusFixture;
      if (command === "get_config") return configFixture;
      if (command === "set_autostart") return result;
      return null;
    });
  }

  it("warns when the task could not be created and the Run key is used", async () => {
    const warning = "Автозапуск включён, но Windows запросит подтверждение при входе.";
    mockAutostart({ mode: "run-key", warning });

    await toggleAutostart(true);

    expect(invokeMock).toHaveBeenCalledWith("set_autostart", { enabled: true });
    expect(toastMock).toHaveBeenCalledWith("warning", warning);
  });

  it("stays silent when the scheduled task was created", async () => {
    mockAutostart({ mode: "task", warning: null });

    await toggleAutostart(true);

    expect(toastMock).not.toHaveBeenCalled();
  });
});

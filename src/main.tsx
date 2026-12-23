import React from "react";
import { listen } from "@tauri-apps/api/event";
import ReactDOM from "react-dom/client";
import App from "./App";
import { TrayPopup } from "./components/TrayPopup";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { invoke } from "@tauri-apps/api/core";
import { installAppLocale } from "./i18n";
import { applyGraphics, type GraphicsStatus } from "./components/GraphicsSettings";
import "./simple-graphics.css";

const label = getCurrentWebviewWindow().label;

async function startApp() {
  const [systemLocale, graphics] = await Promise.all([
    invoke<string | null>("get_system_locale").catch(() => null),
    invoke<GraphicsStatus>("get_graphics_status").catch(() => null),
  ]);
  if (graphics) applyGraphics(graphics);
  if (label === "main") {
    void listen<GraphicsStatus>("graphics-changed", ({ payload }) => {
      applyGraphics(payload);
      window.dispatchEvent(new CustomEvent("graphics-changed", { detail: payload }));
    }).catch(console.error);
  }
  if (label === "tray-popup") {
    window.addEventListener("focus", () => {
      void invoke<GraphicsStatus>("get_graphics_status").then(applyGraphics).catch(() => {});
    });
  }
  const appLocale = installAppLocale(systemLocale ?? undefined);
  await invoke("set_app_locale", { locale: appLocale }).catch((error) => {
    console.error("Failed to synchronize the application locale", error);
  });

  ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
    <React.StrictMode>
      {label === "tray-popup" ? <TrayPopup /> : <App />}
    </React.StrictMode>,
  );
}

void startApp();

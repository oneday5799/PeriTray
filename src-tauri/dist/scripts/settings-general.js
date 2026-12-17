/* settings-general.js — 设置页·通用设置 tab：主题模式/窗口材质/默认打开页/硬件加速/
 *                        开机自启动/软件语言/日志设置/更新开关（更新检测流程在 settings.js 横切共享）
 * 加载序 4/10 · 提供：initGeneralTab() / initLogSettings() / initUpdateSettings()
 * 依赖：common.js(applyThemeMode/showToast) /
 *       settings.js(config/bindToggle/initComboBox/saveConfig) /
 *       i18n.js(i18nLocale / t) */
function initGeneralTab() {
  bindToggle("toggle-autostart", {
    get: () => config.auto_start,
    set: (v) => { config.auto_start = v; }
  });

  initComboBox("combo-default-popup-tab", config.default_popup_tab || "devices", async (val) => {
    config.default_popup_tab = val;
    await saveConfig();
  });

  initComboBox("combo-popup-size", config.popup_size || "default", async (val) => {
    config.popup_size = val;
    await saveConfig();
  });

  bindToggle("toggle-hardware-acceleration", {
    get: () => config.hardware_acceleration || false,
    set: (v) => { config.hardware_acceleration = v; }
  });

  initComboBox("combo-theme-mode", config.theme_mode || "follow_system", async (val) => {
    config.theme_mode = val;
    await saveConfig();
    applyThemeMode(val);
    updateFlyoutBackdrop(config.window_material || "default");
  });

  initComboBox("combo-window-material", config.window_material || "default", async (val) => {
    // 云母在不支持的系统上需提示
    if (val === "mica") {
      const supported = await invoke("check_material_support", { material: "mica" });
      if (!supported) {
        showToast(t("settings.general.material.mica-unsupported"), null, true);
        return;
      }
    }
    config.window_material = val;
    window.__materialChangeInProgress = true;
    await saveConfig();
    updateFlyoutBackdrop(val);
    if (val === "default") {
      // 先移除 CSS 透明规则，再移除 DWM 材质，避免闪烁
      applyMaterialMode(val);
      await invoke("set_window_material", { material: val });
    } else {
      await invoke("set_window_material", { material: val });
      // 等待 DWM 材质生效 + webview 背景透明化后再设置 CSS 属性
      await new Promise(r => setTimeout(r, 200));
      applyMaterialMode(val);
    }
    window.__materialChangeInProgress = false;
  });

  // 只写配置：切语言的即时生效链在后端（置当前语言 → 重建托盘文案 → 广播 locale-changed），
  // 本页由该广播整页重载，判据见 settings.js 的同名监听
  // ✗ 本组合框的按钮初值由 bindComboBox 抄写，装配前必须已 applyI18n()（判据见 i18n.js 的 applyI18n）
  // ✗ 初值的 `||` 回落不得改成 `??`：`normalize_config` 在解析后就按 `VALID_LANGUAGES`
  //   归一语言（脏值不经 `get_config` 出后端），故这里拿到的恒是合法码；`??` 只在
  //   「空串/未登记码」这种不可达输入上生效，而那种值传进 `bindComboBox` 后
  //   `getSelectedIndex()` 匹配不到项会塌回首项 `zh-CN` ⇒ 英文界面显示「简体中文」，比回落更错。
  initComboBox("combo-language", config.language || i18nLocale(), async (val) => {
    config.language = val;
    await saveConfig();
  });
}

function initLogSettings() {
  initComboBox("combo-log-level", config.log_level || "off", async (val) => {
    config.log_level = val;
    await saveConfig();
  });

  initComboBox("combo-log-retention", config.log_retention || "one_day", async (val) => {
    config.log_retention = val;
    await saveConfig();
  });

  document.getElementById("btn-log-dir").addEventListener("click", async () => {
    try {
      await invoke("open_log_dir");
    } catch (e) {
      console.error("Failed to open log dir:", e);
    }
  });
}

function initUpdateSettings() {
  bindToggle("toggle-check-updates", {
    get: () => config.check_updates !== false,
    set: (v) => { config.check_updates = v; },
    onChange: (enabled) => {
      if (!enabled) {
        hideUpdateErrorFlyout();
      } else {
        invoke("get_update_status").then((status) => {
          renderUpdateInfobar(status);
        }).catch(() => {});
      }
    }
  });

  bindToggle("toggle-include-prerelease", {
    get: () => config.include_prerelease || false,
    set: (v) => { config.include_prerelease = v; }
  });

  document.getElementById("btn-check-update").addEventListener("click", () => {
    runUpdateCheck("btn-check-update");
  });
}

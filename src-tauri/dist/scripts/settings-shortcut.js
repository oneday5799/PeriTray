/* settings-shortcut.js — 设置页·快捷键 tab：基础快捷键录制绑定/设备快捷键共享切换/设备快捷键列表
 * 加载序 5/10 · 提供：initShortcutSettings() / initDeviceShortcutSettings() / shortcutRecordHint()
 * 依赖：common.js(invoke/bindShortcutRecorder/describeShortcutError/attachTooltip) /
 *       settings.js(config/bindToggle/saveConfig/showToast) */

// ✓ 「点击录制快捷键」的三个写点共用一枚键、共用本取词点：同一句中文在全文件只允许
//    出现一次，散写 `t("…")` 会让键名出现三份来源。
// ✗ common.js 录制器与 popup-audio.js 的另外五处同名占位必须复用 `common.shortcut.record`，
//    不得另建近义键（那五处尚未入包，交互后仍可能把占位写回中文）。
const shortcutRecordHint = () => t("common.shortcut.record");

function initShortcutSettings() {
  bindToggle("toggle-shortcut-switch-notify", {
    get: () => config.shortcut_switch_notify,
    set: (v) => { config.shortcut_switch_notify = v; }
  });
  bindToggle("toggle-device-shortcut-cycle", {
    get: () => config.enable_device_shortcut_cycle,
    set: (v) => { config.enable_device_shortcut_cycle = v; }
  });

  const actions = [
    { id: "devices", inputId: "shortcut-devices", clearId: "clear-shortcut-devices", configKey: "shortcut_devices" },
    { id: "volume", inputId: "shortcut-volume", clearId: "clear-shortcut-volume", configKey: "shortcut_volume" },
    { id: "volume_up", inputId: "shortcut-volume-up", clearId: "clear-shortcut-volume-up", configKey: "shortcut_volume_up" },
    { id: "volume_down", inputId: "shortcut-volume-down", clearId: "clear-shortcut-volume-down", configKey: "shortcut_volume_down" },
    { id: "volume_mute", inputId: "shortcut-volume-mute", clearId: "clear-shortcut-volume-mute", configKey: "shortcut_volume_mute" },
  ];

  for (const action of actions) {
    const input = document.getElementById(action.inputId);
    const clearBtn = document.getElementById(action.clearId);
    const keyField = action.configKey;

    bindShortcutRecorder(
      input,
      clearBtn,
      () => config[keyField],
      (display, shortcut) => {
        if (shortcut === "") {
          invoke("set_hotkey_config", { action: action.id, key: null })
            .then(() => {
              config[keyField] = null;
              input.value = "";
              clearBtn.style.display = "none";
              input.placeholder = shortcutRecordHint();
            })
            .catch((err) => {
              showToast(describeShortcutError(err, display), null, true);
            });
          return;
        }
        invoke("set_hotkey_config", { action: action.id, key: shortcut })
          .then(async () => {
            config[keyField] = shortcut;
            clearBtn.style.display = "";
            await saveConfig();
            showToast(tf("toast.shortcut.saved", { key: display }));
          })
          .catch((err) => {
            config[keyField] = null;
            input.value = "";
            clearBtn.style.display = "none";
            showToast(describeShortcutError(err, display), null, true);
          });
      }
    );
  }
}

function initDeviceShortcutSettings() {
  const listEl = document.getElementById("device-shortcut-list");
  // 存储所有 recorder 的 dispose 函数，用于清 DOM 前移除
  const disposers = [];

  function render() {
    const shortcuts = config.device_shortcuts || {};
    const ids = Object.keys(shortcuts);

    // 清 DOM 前移除所有旧的 recorder
    for (const dispose of disposers) {
      dispose();
    }
    disposers.length = 0;

    listEl.innerHTML = "";

    if (ids.length === 0) {
      const empty = document.createElement("div");
      empty.className = "shortcut-hint";
      empty.textContent = t("settings.shortcut.device.empty");
      listEl.appendChild(empty);
      return;
    }

    for (const id of ids) {
      const entry = shortcuts[id];
      const item = document.createElement("div");
      item.className = "card";

      const left = document.createElement("div");
      left.className = "card-left";

      const label = document.createElement("span");
      label.className = "card-title device-shortcut-label";
      // ✓ 快捷键条目只有名字 ⇒ 从本页的音频设备列表里取后端算好的 `core_name`，
      //    避免退到 `simplifyDeviceName`（不剥蓝牙后缀）而查不到别名。
      const devHit = (window.__audioDevicesForName || []).find((d) => d.name === entry.name);
      const displayName = window.formatDeviceName(
        entry.name,
        config.device_names || {},
        config.simplify_device_names !== false,
        devHit && devHit.core_name
      );
      label.textContent = displayName;
      window.attachTooltip(label, entry.name, "start");
      left.appendChild(label);
      item.appendChild(left);

      const actions = document.createElement("div");
      actions.className = "card-actions";

      const wrap = document.createElement("div");
      wrap.className = "shortcut-input-wrap";

      const input = document.createElement("input");
      input.type = "text";
      input.className = "shortcut-key-input";
      input.placeholder = shortcutRecordHint();
      input.readOnly = true;

      const clearBtn = document.createElement("button");
      clearBtn.className = "shortcut-clear-btn";
      clearBtn.textContent = "×";
      window.attachTooltip(clearBtn, t("settings.shortcut.clear.tip"), "end");

      const deleteBtn = document.createElement("button");
      deleteBtn.className = "shortcut-delete-btn";
      deleteBtn.textContent = t("common.delete");
      window.attachTooltip(deleteBtn, t("settings.shortcut.delete.tip"), "end");
      deleteBtn.addEventListener("click", async () => {
        try {
          await invoke("remove_device_shortcut", { deviceId: id });
          acceptConfig(await invoke("get_config"));
          render();
        } catch (e) {
          console.error("Failed to remove device shortcut:", e);
        }
      });

      const box = document.createElement("div");
      box.className = "shortcut-key-box";
      box.appendChild(input);
      box.appendChild(clearBtn);

      wrap.appendChild(box);
      wrap.appendChild(deleteBtn);
      actions.appendChild(wrap);
      item.appendChild(actions);
      listEl.appendChild(item);

      const { dispose } = bindShortcutRecorder(
        input,
        clearBtn,
        () => (config.device_shortcuts[id] || {}).shortcut || null,
        (display, shortcut) => {
          if (shortcut === "") {
            invoke("set_device_shortcut", { deviceId: id, name: entry.name, key: null }).catch(() => {});
            config = { ...config };
            config.device_shortcuts = { ...config.device_shortcuts };
            config.device_shortcuts[id] = { ...config.device_shortcuts[id], shortcut: null };
            input.value = "";
            clearBtn.style.display = "none";
            input.placeholder = shortcutRecordHint();
            return;
          }
          invoke("set_device_shortcut", { deviceId: id, name: entry.name, key: shortcut })
            .then(async () => {
              acceptConfig(await invoke("get_config"));
              render();
            })
            .catch((err) => {
              showToast(describeShortcutError(err, display), null, true);
              render();
            });
        }
      );
      disposers.push(dispose);
    }
  }

  render();
}
---
name: openuuyc
description: >-
  Workflows, channel selection rules, and safety guardrails for operating remote
  computers through the OpenUUYC MCP server (`openuuyc`). Use whenever the user
  asks to inspect, troubleshoot, deploy to, automate, wake, transfer files with,
  forward ports on, or remotely assist another computer via OpenUUYC / UU Remote.
---

# OpenUUYC Remote Control & Assistance Playbook

Use this playbook together with the `openuuyc` MCP tools. The MCP tool schemas
define individual parameters; this skill defines **which channel to choose**,
**how to avoid common failure modes**, and **how to leave remote machines clean**.

## 1. Identify Target & Mode First

1. Call `account_status` / `device_list` before assuming a device ID or online state.
2. **Never guess among duplicate device aliases.** Accounts often contain multiple
   online machines with the same name (e.g. two hosts both named `单位电脑`).
   Disambiguate using `device_id`, `online`, `version_name`, `support_wol`, or
   ask the user which `device_id` to target before executing mutating actions.
3. Distinguish **Owned Account Devices** (`session_open` / `device_id` from
   `device_list`) from **Remote Assistance** (helping someone else via 9-digit
   `connect_id` or `uuremote://external/assistance?...` link using `assist_connect`).
4. If the user wants to watch or intervene live (and `gui_hosted: true`), pass
   `show_gui: true` when opening the session or call `ui_show_viewer`.

## 2. Owned Devices: Prefer Zero-Video Channels First

Always open owned devices in `tier: "data_only"` by default and stay off the
video encoder unless the task genuinely requires GUI interaction:

1. **System inspection** -> on OpenUUYC peers, call `remote_system_snapshot` or
   `remote_openuuyc_info` first (zero-shell structured JSON).
2. **Commands, diagnostics, services, builds** -> `terminal_exec` (on OpenUUYC
   peers, automatically uses native structured `ExecProcess` with clean `stdout`/
   `stderr` and supports `program` + `args[]` without shell escaping; use
   `terminal_open`/`terminal_write` only for interactive TUIs). If
   `terminal_status` reports `locked`, ask the user before calling `terminal_unlock`.
3. **Reading/editing/searching text files** -> on OpenUUYC peers, prefer
   `fs_read_text` (supports `tail_lines` / `start_line`), `fs_write_text`,
   `fs_search`, and `fs_stat` over downloading/re-uploading. Use `fs_upload` /
   `fs_download` for binary or bulk transfers.
4. **Accessing remote localhost/LAN services** -> `port_forward_add` +
   `port_forward_probe` (clean up temporary rules with `port_forward_remove`).
5. **Log/crash collection** -> `diag_export_remote` (sanitized bundle).
6. **Offline devices** -> check `support_wol` in `device_get`; wake with
   `device_power(action="wake", wait_online_secs=90)`.

Escalate to `screen_capture` / `input_*` only for graphical apps or desktop-only UI.

## 3. Non-Intrusive GUI Automation (Virtual Display & UIA)

When a GUI task on an owned Windows device might disturb a person sitting at the
physical monitor:

1. Call `display_virtual_create(width=1920, height=1080)` (on OpenUUYC peers,
   `ephemeral: true` works in `data_only` mode with zero video streaming and
   auto-reclaims if disconnected).
2. Scope every `screen_capture` and `input_*` call to that virtual `screen_id`.
3. On OpenUUYC peers, prefer zero-screenshot structured UI tools before taking
   screenshots or guessing pixel coordinates:
   - `ui_list_windows` + `ui_focus_window` to find & restore/focus windows by HWND.
   - `ui_find_elements` (native `FindAllBuildCache` + Chromium/Electron wake-up)
     to search controls across deep DOMs by text or `control_type`.
   - `ui_ocr` (Windows 10/11 native `OcrEngine`) to read structured text & exact
     coordinates from custom-drawn/GPU/canvas apps (`egui`, games, Electron
     canvases) with zero image transfer.
   - `ui_click_text` for one-step structured find + click (tries UIA first,
     automatically falls back to host-side native OCR).
   - `ui_inspect_tree` (wrapper-folded semantic tree) + `ui_invoke` (`default`,
     `invoke`, `select`, `toggle`, `expand`, `collapse`, `scroll_into_view`,
     `set_value`, `focus`).
   - Use `screen_capture(hwnd=...)` only when visual confirmation is needed.
4. When finished, call `input_release_all` and `display_virtual_remove` to restore
   the host display topology.

## 4. Visual Observation & Input Loop

- **Fast snapshots on OpenUUYC peers**: when no GUI viewer is open, `screen_capture`
  and `screen_wait_change` automatically use single-frame host snapshots and
  host-side diffing (zero video encoding).
- **Localize before clicking**: use `ui_inspect_tree` on OpenUUYC peers or
  `screen_capture(grid_overlay=true)` so coordinates are exact.
- **Verify state transitions**: after clicks, hotkeys, or form submits, call
  `screen_wait_change` (or re-capture) before sending the next step. Never fire
  blind sequences of clicks without verifying UI state.
- **Text & clipboard**: `clipboard_get`, `clipboard_set`, and clipboard-backed
  `input_type_text` automatically bypass the local controller clipboard on
  OpenUUYC peers (zero local clipboard pollution).
- **Human collaboration**: when pointing out something on screen to a human, use
  `annotate_draw` (`box` / `polyline` / `laser`) instead of wiggling the cursor.

## 5. Remote Assistance (Helping Another Person's PC)

1. Connect with `assist_connect(connect_id=..., connect_code=...)` or
   `assist_connect(invite_url=...)`, passing `show_gui: true` when helpful so the
   local operator can supervise. If no code is provided, wait patiently while the
   remote user accepts the confirmation popup.
2. **Respect Remote Assistance protocol boundaries**:
   - Standard `terminal_*` and `fs_*` are blocked by default. On an OpenUUYC
     peer, if the assisted user explicitly enables the session-scoped temporary
     toggles («临时诊断命令» / «临时文件读写») in their Control Center,
     `terminal_exec` and `fs_read_text`/`fs_write_text`/`fs_search`/`fs_stat`
     become available for that session only (auto-revoked on disconnect).
   - Otherwise, open a visible desktop shell (`input_key_press(["Win", "r"])` or
     `remote_system_action(action="task_manager")`) and transfer files via
     `clipboard_send_files`.
   - `port_forward_*`, `display_virtual_create`, `display_super_screen`,
     `remote_privacy_screen`, `device_power`, `diag_export_remote`, and
     `remote_openuuyc_upgrade` remain unavailable in assistance mode.
3. **Sensitive windows, passwords & UAC**:
   - Remote Assistance always enforces Sensitive Window Protection on OpenUUYC hosts.
   - Never ask the remote person to type passwords into chat, and never attempt to
     bypass UAC, lock screens, or protected windows.
   - Highlight the target area with `annotate_draw(action="box", ...)` and ask the
     remote user to complete the password/UAC step themselves.

## 6. Privacy, Safety & Cleanup Checklist

- **Secret hygiene**: never echo, persist, or write `connect_code`, `uuremote://`
  invite URLs, Windows account passwords, or HTTP bearer tokens into files or logs.
- **Before ending a task**:
  1. Call `input_release_all` if any keyboard/mouse/touch input was sent.
  2. Call `annotate_draw(action="off")` if any annotations were drawn.
  3. Call `display_virtual_remove` for any temporary virtual screens you created.
  4. Call `session_set_tier(tier="data_only")` if keeping an owned-device session
     open without needing video, or `session_close` when finished (note:
     `session_close` defaults to `close_gui=true` for Remote Assistance and
     `close_gui=false` for owned devices; check `remote_disconnected` in the result).

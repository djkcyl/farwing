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

1. **Commands, diagnostics, services, builds** -> `terminal_exec` (or persistent
   `terminal_open` / `terminal_write` / `terminal_read` for interactive TUIs).
   If `terminal_status` reports `locked`, ask the user before calling `terminal_unlock`.
2. **Reading/writing/moving files** -> `fs_list`, `fs_upload`, `fs_download`,
   `fs_mkdir`, `fs_rename`, `fs_delete`.
3. **Accessing remote localhost/LAN services** -> `port_forward_add` +
   `port_forward_probe` (clean up temporary rules with `port_forward_remove`).
4. **Log/crash collection** -> `diag_export_remote` (sanitized bundle).
5. **Offline devices** -> check `support_wol` in `device_get`; wake with
   `device_power(action="wake", wait_online_secs=90)`.

Escalate to `screen_capture` / `input_*` only for graphical apps or desktop-only UI.

## 3. Non-Intrusive GUI Automation (Virtual Display)

When a GUI task on an owned Windows device might disturb a person sitting at the
physical monitor:

1. Call `screen_list` and check `topology_support.create`.
2. If supported, call `display_virtual_create(width=1920, height=1080)` and record
   the returned `created_screen_ids`.
3. Scope every `screen_capture` and `input_*` call to that virtual `screen_id`.
4. When finished, call `input_release_all` and `display_virtual_remove` to restore
   the host display topology.

## 4. Visual Observation & Input Loop

- **Localize before clicking**: use `screen_capture(grid_overlay=true)` so the
  10x10 normalized coordinate grid (`0.0–1.0`) gives exact click targets.
- **Verify state transitions**: after clicks, hotkeys, or form submits, call
  `screen_wait_change` (or re-capture) before sending the next step. Never fire
  blind sequences of clicks without verifying UI state.
- **Text entry**: use `input_type_text` for normal input; for long or multi-line
  text, prefer `clipboard_set` + `input_key_press(["Ctrl", "v"])` (or `["Cmd", "v"]`
  on macOS).
- **Human collaboration**: when pointing out something on screen to a human, use
  `annotate_draw` (`box` / `polyline` / `laser`) instead of wiggling the cursor.

## 5. Remote Assistance (Helping Another Person's PC)

1. Connect with `assist_connect(connect_id=..., connect_code=...)` or
   `assist_connect(invite_url=...)`, passing `show_gui: true` when helpful so the
   local operator can supervise. If no code is provided, wait patiently while the
   remote user accepts the confirmation popup.
2. **Respect Remote Assistance protocol boundaries** — do NOT invoke:
   - `terminal_*` -> instead open a desktop shell visibly (`input_key_press(["Win", "r"])`
     or `remote_system_action(action="task_manager")`) and work via `input_type_text`
     + `screen_capture`.
   - `fs_*` -> instead send repair scripts/tools with `clipboard_send_files`
     (requires clipboard file copy enabled on the peer).
   - `port_forward_*`, `display_virtual_create`, `display_super_screen`,
     `remote_privacy_screen`, `device_power`, `diag_export_remote` -> unavailable
     in assistance mode.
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
  4. Call `session_set_tier(tier="data_only")` if keeping the session open without
     needing video, or `session_close` when the task is complete.

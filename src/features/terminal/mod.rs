//! Remote Terminal (远程终端) — official 4.51 wire-compatible controller & host.

pub(crate) mod controller;
pub(crate) mod host;
pub(crate) mod protocol;
pub(crate) mod transport;

pub(crate) use transport::Transport;

#[cfg(test)]
mod e2e_tests {
    use super::controller::emulator::Emulator;
    use super::protocol::{
        CodeMessagePayload, Frame, FrameType, KillSessionPayload, NativeMessage, OPTION_CLI_MUX,
        OpenPayload, Packet, ResizePayload, SessionSummary, TerminalPb,
    };
    use super::Transport;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use webrtc::api::APIBuilder;
    use webrtc::peer_connection::configuration::RTCConfiguration;

    async fn recv_packet(rx: &mut mpsc::UnboundedReceiver<Vec<u8>>, timeout: Duration) -> Packet {
        let bytes = tokio::time::timeout(timeout, rx.recv())
            .await
            .expect("timed out waiting for WebRTC terminal packet")
            .expect("WebRTC terminal channel closed unexpectedly");
        Packet::decode(&bytes).expect("decode terminal packet")
    }

    fn emulator_text(emu: &Emulator) -> String {
        let frame = emu.render();
        let mut out = String::new();
        for row in &frame.rows_cells {
            for cell in row {
                out.push(cell.ch);
            }
            out.push('\n');
        }
        out
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn webrtc_loopback_full_terminal_lifecycle_and_oudiag_coexistence() {
        let api = APIBuilder::new().build();
        let pc_ctrl = Arc::new(
            api.new_peer_connection(RTCConfiguration::default())
                .await
                .expect("create controller PC"),
        );
        let pc_host = Arc::new(
            api.new_peer_connection(RTCConfiguration::default())
                .await
                .expect("create host PC"),
        );

        let ctrl_transport = Arc::new(Transport::default());
        let mut ctrl_rx = ctrl_transport.subscribe();
        let diag_seen = Arc::new(AtomicBool::new(false));
        let diag_seen_host = Arc::clone(&diag_seen);

        // Create real BINARY_DATA_CHANNEL on controller.
        let dc_ctrl = pc_ctrl
            .create_data_channel(crate::diagnostics::remote::CHANNEL, None)
            .await
            .expect("create BINARY_DATA_CHANNEL");
        ctrl_transport.bind(&dc_ctrl);
        let t_open = Arc::clone(&ctrl_transport);
        dc_ctrl.on_open(Box::new(move || {
            t_open.wake();
            Box::pin(async {})
        }));
        let t_msg = Arc::clone(&ctrl_transport);
        dc_ctrl.on_message(Box::new(move |msg| {
            if !crate::diagnostics::remote::is_packet(&msg.data) {
                t_msg.receive(&msg.data);
            }
            Box::pin(async {})
        }));

        // Host lease with remote_terminal initially enabled.
        let host_handle = crate::features::host::Handle::default();
        host_handle.set_allowed(true);
        host_handle.set_terminal_allowed(true).unwrap();
        let access_req = host_handle.subscribe().borrow().clone().unwrap();
        let session_lease = host_handle.lease(&access_req).peer_lease().unwrap();
        let connected = Arc::new(AtomicBool::new(true));
        let stop = CancellationToken::new();

        let (host_receiver, host_input) =
            super::host::Receiver::new((*session_lease).clone(), Arc::clone(&connected), true);
        let host_worker = tokio::spawn(super::host::run(host_input, stop.clone()));

        let host_recv_cb = host_receiver.clone();
        pc_host.on_data_channel(Box::new(move |ch| {
            let receiver = host_recv_cb.clone();
            let diag_flag = Arc::clone(&diag_seen_host);
            Box::pin(async move {
                assert_eq!(ch.label(), crate::diagnostics::remote::CHANNEL);
                receiver.bind(&ch);
                let r_msg = receiver.clone();
                ch.on_message(Box::new(move |msg| {
                    if crate::diagnostics::remote::is_packet(&msg.data) {
                        diag_flag.store(true, Ordering::Release);
                    } else {
                        r_msg.receive(&msg.data);
                    }
                    Box::pin(async {})
                }));
                let r_close = receiver.clone();
                ch.on_close(Box::new(move || {
                    r_close.close();
                    Box::pin(async {})
                }));
            })
        }));

        // Complete local WebRTC ICE + DTLS + SCTP handshake.
        let offer = pc_ctrl.create_offer(None).await.expect("create offer");
        let mut gather_ctrl = pc_ctrl.gathering_complete_promise().await;
        pc_ctrl
            .set_local_description(offer)
            .await
            .expect("ctrl set local");
        let _ = gather_ctrl.recv().await;
        let full_offer = pc_ctrl.local_description().await.unwrap();
        pc_host
            .set_remote_description(full_offer)
            .await
            .expect("host set remote");
        let answer = pc_host.create_answer(None).await.expect("create answer");
        let mut gather_host = pc_host.gathering_complete_promise().await;
        pc_host
            .set_local_description(answer)
            .await
            .expect("host set local");
        let _ = gather_host.recv().await;
        let full_answer = pc_host.local_description().await.unwrap();
        pc_ctrl
            .set_remote_description(full_answer)
            .await
            .expect("ctrl set remote");

        ctrl_transport
            .wait_ready()
            .await
            .expect("BINARY_DATA_CHANNEL open");
        // Give host on_data_channel callback a brief tick to finish binding.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // 1. Interleave an OUDIAG01 packet to prove coexistence on BINARY_DATA_CHANNEL.
        ctrl_transport
            .send_raw(bytes::Bytes::from_static(b"OUDIAG01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00{}"))
            .await
            .expect("send OUDIAG01 probe");

        // 2. CheckEnvReq -> CheckEnvResp(0, "ok") + OUTERM01 Hello & SessionsMeta.
        ctrl_transport
            .send_packet(&Packet::Pb(TerminalPb::CheckEnvReq { request_id: 101 }))
            .await
            .unwrap();
        let mut saw_check_env = false;
        let mut saw_native_hello = false;
        let mut saw_native_meta = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(saw_check_env && saw_native_hello && saw_native_meta) && Instant::now() < deadline {
            match recv_packet(&mut ctrl_rx, Duration::from_secs(3)).await {
                Packet::Pb(TerminalPb::CheckEnvResp {
                    request_id: 101,
                    code: 0,
                    message,
                }) => {
                    assert_eq!(message, "ok");
                    saw_check_env = true;
                }
                Packet::Native(NativeMessage::Hello { version, shells }) => {
                    assert_eq!(version, 1);
                    assert!(
                        shells.iter().any(|s| s.id == "cmd"),
                        "discovered shells missing cmd: {shells:?}"
                    );
                    assert!(
                        shells.iter().any(|s| s.id == "powershell" || s.id == "pwsh"),
                        "discovered shells missing powershell: {shells:?}"
                    );
                    saw_native_hello = true;
                }
                Packet::Native(NativeMessage::SessionsMeta { .. }) => {
                    saw_native_meta = true;
                }
                other => panic!("unexpected packet during CheckEnv handshake: {other:?}"),
            }
        }
        assert!(saw_check_env && saw_native_hello && saw_native_meta);
        assert!(
            diag_seen.load(Ordering::Acquire),
            "OUDIAG01 packet should have been routed to diagnostics handler"
        );

        // 3. Open without option:"cli_mux" must be rejected with Error(1004, "client_version_too_low").
        let bad_open = Frame::json(
            FrameType::Open,
            0,
            &OpenPayload {
                cols: 80,
                rows: 24,
                option: String::new(),
                shell: Some("cmd".into()),
                name: None,
            },
        )
        .unwrap();
        ctrl_transport
            .send_packet(&Packet::Frame(bad_open))
            .await
            .unwrap();
        let pkt = recv_packet(&mut ctrl_rx, Duration::from_secs(5)).await;
        match pkt {
            Packet::Frame(f) if f.kind == FrameType::Error => {
                let err: CodeMessagePayload = serde_json::from_slice(&f.payload).unwrap();
                assert_eq!(err.code, 1004);
                assert_eq!(err.message, "client_version_too_low");
            }
            other => panic!("expected Error(1004), got {other:?}"),
        }

        // 4. Open CMD session with option:"cli_mux".
        let open_cmd = Frame::json(
            FrameType::Open,
            0,
            &OpenPayload {
                cols: 100,
                rows: 30,
                option: OPTION_CLI_MUX.into(),
                shell: Some("cmd".into()),
                name: Some("e2e-cmd".into()),
            },
        )
        .unwrap();
        ctrl_transport
            .send_packet(&Packet::Frame(open_cmd))
            .await
            .unwrap();

        let mut cmd_sid = 0u32;
        let mut saw_changed = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while cmd_sid == 0 && Instant::now() < deadline {
            match recv_packet(&mut ctrl_rx, Duration::from_secs(5)).await {
                Packet::Frame(f) if f.kind == FrameType::OpenResp => {
                    let resp: CodeMessagePayload = serde_json::from_slice(&f.payload).unwrap();
                    assert_eq!(resp.code, 0, "open cmd failed: {resp:?}");
                    cmd_sid = f.session_id;
                }
                Packet::Pb(TerminalPb::SessionChanged) => saw_changed = true,
                _ => {}
            }
        }
        assert!(cmd_sid > 0);

        // 5. Resize + Stdin -> real Stdout over WebRTC -> alacritty_terminal Emulator.
        let resize = Frame::json(
            FrameType::Resize,
            cmd_sid,
            &ResizePayload {
                cols: 110,
                rows: 32,
            },
        )
        .unwrap();
        ctrl_transport
            .send_packet(&Packet::Frame(resize))
            .await
            .unwrap();
        ctrl_transport
            .send_packet(&Packet::Frame(Frame::new(
                FrameType::Stdin,
                cmd_sid,
                b"for /L %i in (1,1,45) do @echo SCROLL_LINE_%i\r\necho E2E_WEBRTC_PASS_451\r\n"
                    .to_vec(),
            )))
            .await
            .unwrap();

        let mut emu = Emulator::new(110, 32);
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut found_cmd = false;
        while Instant::now() < deadline {
            match recv_packet(&mut ctrl_rx, Duration::from_secs(3)).await {
                Packet::Frame(f) if f.kind == FrameType::Stdout && f.session_id == cmd_sid => {
                    emu.feed(&f.payload);
                    if emulator_text(&emu).contains("E2E_WEBRTC_PASS_451") {
                        found_cmd = true;
                        break;
                    }
                }
                Packet::Pb(TerminalPb::SessionChanged) => saw_changed = true,
                _ => {}
            }
        }
        assert!(found_cmd, "emulator text missing marker: {}", emulator_text(&emu));
        assert!(saw_changed, "expected TerminalSessionChanged broadcast");

        // 6. RenameSessionReq -> RenameSessionResp(0).
        ctrl_transport
            .send_packet(&Packet::Pb(TerminalPb::RenameSessionReq {
                request_id: 202,
                session_id: cmd_sid,
                name: "e2e-renamed".into(),
            }))
            .await
            .unwrap();
        let mut renamed_ok = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !renamed_ok && Instant::now() < deadline {
            if let Packet::Pb(TerminalPb::RenameSessionResp {
                request_id: 202,
                session_id,
                code,
                ..
            }) = recv_packet(&mut ctrl_rx, Duration::from_secs(3)).await
            {
                assert_eq!(session_id, cmd_sid);
                assert_eq!(code, 0);
                renamed_ok = true;
            }
        }
        assert!(renamed_ok);

        // 7. Detach and reattach -> verify native 512 KiB history replay restores BOTH
        //    scrolled-off history (`SCROLL_LINE_1`) and latest output (`E2E_WEBRTC_PASS_451`).
        ctrl_transport
            .send_packet(&Packet::Frame(Frame::new(
                FrameType::Detach,
                cmd_sid,
                Vec::new(),
            )))
            .await
            .unwrap();
        let reattach = Frame::json(
            FrameType::Open,
            cmd_sid,
            &OpenPayload {
                cols: 110,
                rows: 32,
                option: OPTION_CLI_MUX.into(),
                shell: None,
                name: None,
            },
        )
        .unwrap();
        ctrl_transport
            .send_packet(&Packet::Frame(reattach))
            .await
            .unwrap();

        let mut fresh_emu = Emulator::new(110, 32);
        let mut reattach_open_ok = false;
        let mut reattach_replayed = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(reattach_open_ok && reattach_replayed) && Instant::now() < deadline {
            match recv_packet(&mut ctrl_rx, Duration::from_secs(3)).await {
                Packet::Frame(f) if f.kind == FrameType::OpenResp && f.session_id == cmd_sid => {
                    let resp: CodeMessagePayload = serde_json::from_slice(&f.payload).unwrap();
                    assert_eq!(resp.code, 0);
                    reattach_open_ok = true;
                }
                Packet::Frame(f) if f.kind == FrameType::Stdout && f.session_id == cmd_sid => {
                    fresh_emu.feed(&f.payload);
                    if emulator_text(&fresh_emu).contains("E2E_WEBRTC_PASS_451") {
                        reattach_replayed = true;
                    }
                }
                _ => {}
            }
        }
        assert!(reattach_open_ok && reattach_replayed, "reattach replay failed");
        assert!(
            fresh_emu.history_size() > 0,
            "native replay should populate scrollback history (got history_size=0)"
        );
        fresh_emu.scroll_to_offset(fresh_emu.history_size());
        assert!(
            emulator_text(&fresh_emu).contains("SCROLL_LINE_1"),
            "scrolled-to-top replay missing SCROLL_LINE_1: {}",
            emulator_text(&fresh_emu)
        );

        // 8. ListSessionsReq -> verify renamed session is listed as running.
        ctrl_transport
            .send_packet(&Packet::Frame(Frame::new(
                FrameType::ListSessionsReq,
                0,
                Vec::new(),
            )))
            .await
            .unwrap();
        let mut listed = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !listed && Instant::now() < deadline {
            if let Packet::Frame(f) = recv_packet(&mut ctrl_rx, Duration::from_secs(3)).await {
                if f.kind == FrameType::ListSessionsResp {
                    let sessions: Vec<SessionSummary> = serde_json::from_slice(&f.payload).unwrap();
                    assert!(
                        sessions
                            .iter()
                            .any(|s| s.session_id == cmd_sid && s.name == "e2e-renamed" && s.is_running()),
                        "missing renamed session in list: {sessions:?}"
                    );
                    listed = true;
                }
            }
        }
        assert!(listed);

        // 9. Open a second PowerShell session concurrently & verify execution.
        let open_ps = Frame::json(
            FrameType::Open,
            0,
            &OpenPayload {
                cols: 100,
                rows: 30,
                option: OPTION_CLI_MUX.into(),
                shell: Some("powershell".into()),
                name: Some("e2e-ps".into()),
            },
        )
        .unwrap();
        ctrl_transport
            .send_packet(&Packet::Frame(open_ps))
            .await
            .unwrap();
        let mut ps_sid = 0u32;
        let deadline = Instant::now() + Duration::from_secs(10);
        while ps_sid == 0 && Instant::now() < deadline {
            if let Packet::Frame(f) = recv_packet(&mut ctrl_rx, Duration::from_secs(5)).await {
                if f.kind == FrameType::OpenResp {
                    let resp: CodeMessagePayload = serde_json::from_slice(&f.payload).unwrap();
                    assert_eq!(resp.code, 0, "open powershell failed: {resp:?}");
                    ps_sid = f.session_id;
                }
            }
        }
        assert!(ps_sid > 0 && ps_sid != cmd_sid);
        ctrl_transport
            .send_packet(&Packet::Frame(Frame::new(
                FrameType::Stdin,
                ps_sid,
                b"Write-Output ('PS_E2E_' + (20 + 22))\r\n".to_vec(),
            )))
            .await
            .unwrap();
        let mut ps_emu = Emulator::new(100, 30);
        let mut found_ps = false;
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Packet::Frame(f) = recv_packet(&mut ctrl_rx, Duration::from_secs(5)).await {
                if f.kind == FrameType::Stdout && f.session_id == ps_sid {
                    ps_emu.feed(&f.payload);
                    if emulator_text(&ps_emu).contains("PS_E2E_42") {
                        found_ps = true;
                        break;
                    }
                }
            }
        }
        assert!(found_ps, "powershell output missing PS_E2E_42: {}", emulator_text(&ps_emu));

        // 9b. Verify rename conflict returns official code 3 ("session_name_conflict").
        ctrl_transport
            .send_packet(&Packet::Pb(TerminalPb::RenameSessionReq {
                request_id: 205,
                session_id: ps_sid,
                name: "e2e-renamed".into(),
            }))
            .await
            .unwrap();
        let mut conflict_checked = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !conflict_checked && Instant::now() < deadline {
            if let Packet::Pb(TerminalPb::RenameSessionResp {
                request_id: 205,
                code,
                message,
                ..
            }) = recv_packet(&mut ctrl_rx, Duration::from_secs(3)).await
            {
                assert_eq!(code, 3, "expected official conflict code 3, got {code} ({message})");
                conflict_checked = true;
            }
        }
        assert!(conflict_checked);

        // 10. Kill both sessions cleanly.
        for sid in [cmd_sid, ps_sid] {
            let kill = Frame::json(
                FrameType::KillSessionReq,
                sid,
                &KillSessionPayload { session_id: sid },
            )
            .unwrap();
            ctrl_transport
                .send_packet(&Packet::Frame(kill))
                .await
                .unwrap();
            let mut killed = false;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !killed && Instant::now() < deadline {
                if let Packet::Frame(f) = recv_packet(&mut ctrl_rx, Duration::from_secs(3)).await {
                    if f.kind == FrameType::KillSessionResp {
                        let resp: CodeMessagePayload = serde_json::from_slice(&f.payload).unwrap();
                        assert_eq!(resp.code, 0);
                        killed = true;
                    }
                }
            }
            assert!(killed);
        }

        // 11. Mid-session revocation: disable remote_terminal -> CheckEnvReq immediately returns code 5.
        host_handle.set_terminal_allowed(false).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        ctrl_transport
            .send_packet(&Packet::Pb(TerminalPb::CheckEnvReq { request_id: 303 }))
            .await
            .unwrap();
        let mut revoked_ok = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !revoked_ok && Instant::now() < deadline {
            if let Packet::Pb(TerminalPb::CheckEnvResp {
                request_id: 303,
                code,
                ..
            }) = recv_packet(&mut ctrl_rx, Duration::from_secs(3)).await
            {
                assert_eq!(code, 5, "expected revoked code 5");
                revoked_ok = true;
            }
        }
        assert!(revoked_ok);

        // Clean teardown.
        stop.cancel();
        let _ = host_worker.await;
        let _ = pc_ctrl.close().await;
        let _ = pc_host.close().await;
        super::host::store::Store::global().kill_all();
    }
}

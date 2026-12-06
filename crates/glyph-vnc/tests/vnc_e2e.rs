use flate2::{Compress, Compression, FlushCompress};
use glyph_core::models::{AuthMethod, ConnectionConfig};
use glyph_core::ssh::{HostKeyPrompt, SessionEvent, SshSession};
use glyph_vnc::{
    connect_vnc_stream, connect_vnc_stream_with_timeout, vnc_encrypt_challenge, VncEvent,
};
use russh::keys::{Algorithm, HashAlg, PrivateKey};
use russh::server::{self, Auth, ChannelOpenHandle, Config, Handler, Msg, Session};
use russh::{Channel, ChannelId};
use ssh_key::{getrandom::SysRng, rand_core::UnwrapErr};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Mutex};

// ── Mock RFB 3.8 Server ───────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum MockInputEvent {
    Key { down: bool, keysym: u32 },
    Pointer { mask: u8, x: u16, y: u16 },
    CutText(String),
}

async fn spawn_mock_rfb_server(
    expected_password: &'static str,
    input_log: Arc<Mutex<Vec<MockInputEvent>>>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let join = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let log_ref = Arc::clone(&input_log);
            tokio::spawn(async move {
                // 1. Version
                if sock.write_all(b"RFB 003.008\n").await.is_err() {
                    return;
                }
                let mut cli_ver = [0u8; 12];
                if sock.read_exact(&mut cli_ver).await.is_err() {
                    return;
                }

                // 2. Security types: offer [2] (VNC Auth)
                let _ = sock.write_all(&[1u8, 2u8]).await;
                let Ok(chosen) = sock.read_u8().await else {
                    return;
                };
                if chosen != 2 {
                    return;
                }

                let challenge: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
                let _ = sock.write_all(&challenge).await;
                let mut resp = [0u8; 16];
                if sock.read_exact(&mut resp).await.is_err() {
                    return;
                }

                let expected = vnc_encrypt_challenge(expected_password, &challenge);
                if resp != expected {
                    let _ = sock.write_all(&1u32.to_be_bytes()).await;
                    let reason = b"Invalid password";
                    let _ = sock.write_all(&(reason.len() as u32).to_be_bytes()).await;
                    let _ = sock.write_all(reason).await;
                    return;
                }
                let _ = sock.write_all(&0u32.to_be_bytes()).await;

                // 3. ClientInit + ServerInit (8x8)
                let Ok(_shared) = sock.read_u8().await else {
                    return;
                };
                let mut srv_init = Vec::new();
                srv_init.extend_from_slice(&8u16.to_be_bytes());
                srv_init.extend_from_slice(&8u16.to_be_bytes());
                srv_init
                    .extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0]);
                let name = b"Glyph-Mock-VNC";
                srv_init.extend_from_slice(&(name.len() as u32).to_be_bytes());
                srv_init.extend_from_slice(name);
                let _ = sock.write_all(&srv_init).await;

                let mut update_step = 0u8;
                let mut z_comp = Compress::new(Compression::default(), true);
                let mut zrle_comp = Compress::new(Compression::default(), true);

                while let Ok(mtype) = sock.read_u8().await {
                    match mtype {
                        0 => {
                            let mut rest = [0u8; 19];
                            if sock.read_exact(&mut rest).await.is_err() {
                                break;
                            }
                        }
                        2 => {
                            let _ = sock.read_u8().await;
                            let Ok(cnt) = sock.read_u16().await else {
                                break;
                            };
                            let mut encs = vec![0u8; (cnt as usize) * 4];
                            if sock.read_exact(&mut encs).await.is_err() {
                                break;
                            }
                        }
                        3 => {
                            let mut req = [0u8; 9];
                            if sock.read_exact(&mut req).await.is_err() {
                                break;
                            }
                            if update_step == 0 {
                                // Frame 1: Raw red 4x4 at (0,0) + CopyRect to (4,0)
                                let mut upd = Vec::new();
                                upd.push(0); // FramebufferUpdate
                                upd.push(0);
                                upd.extend_from_slice(&2u16.to_be_bytes()); // 2 rects
                                                                            // Rect 1: Raw 4x4 @ (0,0) -> wire alpha=0 intentionally
                                upd.extend_from_slice(&0u16.to_be_bytes());
                                upd.extend_from_slice(&0u16.to_be_bytes());
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&0i32.to_be_bytes());
                                for _ in 0..16 {
                                    upd.extend_from_slice(&[255, 0, 0, 0]);
                                }
                                // Rect 2: CopyRect 4x4 from (0,0) to (4,0)
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&0u16.to_be_bytes());
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&1i32.to_be_bytes());
                                upd.extend_from_slice(&0u16.to_be_bytes());
                                upd.extend_from_slice(&0u16.to_be_bytes());

                                let _ = sock.write_all(&upd).await;
                                update_step = 1;
                            } else if update_step == 1 {
                                // ServerCutText + Frame 2: Zlib green 4x4 at (0,4) + DesktopSize 16x12
                                let clip = b"remote-clip";
                                let mut cut = vec![3, 0, 0, 0];
                                cut.extend_from_slice(&(clip.len() as u32).to_be_bytes());
                                cut.extend_from_slice(clip);
                                let _ = sock.write_all(&cut).await;

                                let mut green_raw = Vec::with_capacity(64);
                                for _ in 0..16 {
                                    green_raw.extend_from_slice(&[0, 255, 0, 0]);
                                }
                                let mut z_out = vec![0u8; 256];
                                let b_out = z_comp.total_out();
                                let _ =
                                    z_comp.compress(&green_raw, &mut z_out, FlushCompress::Sync);
                                let produced = (z_comp.total_out() - b_out) as usize;
                                z_out.truncate(produced);

                                let mut upd = Vec::new();
                                upd.push(0);
                                upd.push(0);
                                upd.extend_from_slice(&1u16.to_be_bytes());
                                upd.extend_from_slice(&0u16.to_be_bytes());
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&6i32.to_be_bytes()); // Zlib
                                upd.extend_from_slice(&(z_out.len() as u32).to_be_bytes());
                                upd.extend_from_slice(&z_out);
                                let _ = sock.write_all(&upd).await;
                                update_step = 2;
                            } else if update_step == 2 {
                                // Frame 3: DesktopSize resize -> 16x12
                                let mut upd = Vec::new();
                                upd.push(0);
                                upd.push(0);
                                upd.extend_from_slice(&1u16.to_be_bytes());
                                upd.extend_from_slice(&0u16.to_be_bytes());
                                upd.extend_from_slice(&0u16.to_be_bytes());
                                upd.extend_from_slice(&16u16.to_be_bytes());
                                upd.extend_from_slice(&12u16.to_be_bytes());
                                upd.extend_from_slice(&(-223i32).to_be_bytes());
                                let _ = sock.write_all(&upd).await;
                                update_step = 3;
                            } else if update_step == 3 {
                                // Frame 4: Zlib blue 2x2 at (10,10) on the resized screen,
                                // continuing the same deflate stream as before the resize.
                                let mut blue_raw = Vec::with_capacity(16);
                                for _ in 0..4 {
                                    blue_raw.extend_from_slice(&[0, 0, 255, 0]);
                                }
                                let mut z_out = vec![0u8; 256];
                                let b_out = z_comp.total_out();
                                let _ = z_comp.compress(&blue_raw, &mut z_out, FlushCompress::Sync);
                                let produced = (z_comp.total_out() - b_out) as usize;
                                z_out.truncate(produced);

                                let mut upd = vec![0, 0];
                                upd.extend_from_slice(&1u16.to_be_bytes());
                                upd.extend_from_slice(&10u16.to_be_bytes());
                                upd.extend_from_slice(&10u16.to_be_bytes());
                                upd.extend_from_slice(&2u16.to_be_bytes());
                                upd.extend_from_slice(&2u16.to_be_bytes());
                                upd.extend_from_slice(&6i32.to_be_bytes()); // Zlib
                                upd.extend_from_slice(&(z_out.len() as u32).to_be_bytes());
                                upd.extend_from_slice(&z_out);
                                let _ = sock.write_all(&upd).await;
                                update_step = 4;
                            } else if update_step == 4 {
                                // Frame 5: Hextile 4x4 at (0,0): background [9,8,7] with one
                                // foreground subrect [50,60,70] 1x1 at (3,3).
                                let mut upd = vec![0, 0];
                                upd.extend_from_slice(&1u16.to_be_bytes());
                                upd.extend_from_slice(&0u16.to_be_bytes());
                                upd.extend_from_slice(&0u16.to_be_bytes());
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&5i32.to_be_bytes()); // Hextile
                                upd.push(2 | 4 | 8);
                                upd.extend_from_slice(&[9, 8, 7, 0]);
                                upd.extend_from_slice(&[50, 60, 70, 0]);
                                upd.push(1);
                                upd.push(0x33);
                                upd.push(0x00);
                                let _ = sock.write_all(&upd).await;
                                update_step = 5;
                            } else if update_step == 5 {
                                // Frame 6: ZRLE 4x4 at (4,4): one solid tile [1,2,3].
                                let tile = [1u8, 1, 2, 3];
                                let mut z_out = vec![0u8; 256];
                                let b_out = zrle_comp.total_out();
                                let _ = zrle_comp.compress(&tile, &mut z_out, FlushCompress::Sync);
                                let produced = (zrle_comp.total_out() - b_out) as usize;
                                z_out.truncate(produced);

                                let mut upd = vec![0, 0];
                                upd.extend_from_slice(&1u16.to_be_bytes());
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&4u16.to_be_bytes());
                                upd.extend_from_slice(&16i32.to_be_bytes()); // ZRLE
                                upd.extend_from_slice(&(z_out.len() as u32).to_be_bytes());
                                upd.extend_from_slice(&z_out);
                                let _ = sock.write_all(&upd).await;
                                update_step = 6;
                            }
                        }
                        4 => {
                            let Ok(down) = sock.read_u8().await else {
                                break;
                            };
                            let mut pad = [0u8; 2];
                            if sock.read_exact(&mut pad).await.is_err() {
                                break;
                            }
                            let Ok(keysym) = sock.read_u32().await else {
                                break;
                            };
                            log_ref.lock().await.push(MockInputEvent::Key {
                                down: down != 0,
                                keysym,
                            });
                        }
                        5 => {
                            let Ok(mask) = sock.read_u8().await else {
                                break;
                            };
                            let Ok(x) = sock.read_u16().await else { break };
                            let Ok(y) = sock.read_u16().await else { break };
                            log_ref
                                .lock()
                                .await
                                .push(MockInputEvent::Pointer { mask, x, y });
                        }
                        6 => {
                            let mut pad = [0u8; 3];
                            if sock.read_exact(&mut pad).await.is_err() {
                                break;
                            }
                            let Ok(len) = sock.read_u32().await else {
                                break;
                            };
                            let mut buf = vec![0u8; len as usize];
                            if sock.read_exact(&mut buf).await.is_err() {
                                break;
                            }
                            log_ref.lock().await.push(MockInputEvent::CutText(
                                String::from_utf8_lossy(&buf).into_owned(),
                            ));
                        }
                        _ => break,
                    }
                }
            });
        }
    });

    (port, join)
}

// ── Minimal SSH Server with direct-tcpip tunneling ────────────────────────────

struct TunnelOnlySshHandler;

impl Handler for TunnelOnlySshHandler {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user == "vncuser" && password == "sshpass" {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        _data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        let handle = session.handle();
        let _ = handle.data(channel, "ubuntu\n").await;
        let _ = handle.exit_status_request(channel, 0).await;
        let _ = handle.eof(channel).await;
        let _ = handle.close(channel).await;
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Ok(mut target) =
            tokio::net::TcpStream::connect((host_to_connect, port_to_connect as u16)).await
        {
            reply.accept().await;
            tokio::spawn(async move {
                let mut stream = channel.into_stream();
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut target).await;
            });
        } else {
            reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
        }
        Ok(())
    }
}

#[tokio::test]
async fn vnc_over_ssh_tunnel_auth_render_zlib_resize_and_input_e2e() {
    let input_log = Arc::new(Mutex::new(Vec::new()));
    let (vnc_port, vnc_task) = spawn_mock_rfb_server("vncpass", Arc::clone(&input_log)).await;

    // 1. Direct wrong-password test
    {
        let sock = tokio::net::TcpStream::connect(("127.0.0.1", vnc_port))
            .await
            .unwrap();
        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        let err = connect_vnc_stream(sock, Some("wrongpw".into()), ev_tx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Invalid password"));
    }

    // 2. Spin up SSH server and tunnel VNC over `open_direct_tcpip`
    let host_key = PrivateKey::random(&mut UnwrapErr(SysRng), Algorithm::Ed25519).unwrap();
    let fp = host_key
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string();
    let cfg = Arc::new(Config {
        keys: vec![host_key],
        auth_rejection_time: Duration::from_millis(10),
        auth_rejection_time_initial: Some(Duration::from_millis(0)),
        ..Default::default()
    });

    let ssh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ssh_port = ssh_listener.local_addr().unwrap().port();
    let ssh_task = tokio::spawn(async move {
        while let Ok((stream, _)) = ssh_listener.accept().await {
            let cfg_c = Arc::clone(&cfg);
            tokio::spawn(async move {
                if let Ok(sess) = server::run_stream(cfg_c, stream, TunnelOnlySshHandler).await {
                    let _ = sess.await;
                }
            });
        }
    });

    let mut known_hosts = HashMap::new();
    known_hosts.insert(format!("127.0.0.1:{ssh_port}"), fp);

    let (ev_tx, mut ssh_ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let (hk_tx, _hk_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();
    tokio::spawn(async move { while ssh_ev_rx.recv().await.is_some() {} });

    let ssh_session = SshSession::connect(
        ConnectionConfig {
            host: "127.0.0.1".into(),
            port: ssh_port,
            username: "vncuser".into(),
            password: Some("sshpass".into()),
            auth_method: AuthMethod::Password,
            ..Default::default()
        },
        known_hosts,
        ev_tx,
        hk_tx,
    )
    .await
    .unwrap()
    .session;

    let tunnel_stream = ssh_session
        .open_direct_tcpip("127.0.0.1", vnc_port)
        .await
        .unwrap();

    let (vnc_tx, mut vnc_rx) = mpsc::unbounded_channel::<VncEvent>();
    let vnc_handle = connect_vnc_stream(tunnel_stream, Some("vncpass".into()), vnc_tx)
        .await
        .unwrap();

    vnc_handle.send_pointer(2, 3, 1);
    vnc_handle.send_key(b'g' as u32, true);
    vnc_handle.send_key(b'g' as u32, false);
    vnc_handle.send_clipboard("hello-from-glyph".into());
    // Two wheel clicks down at (5,6) while the left button is held.
    vnc_handle.send_wheel(5, 6, 1, 1 << 4, 2);

    let mut connected_name = None;
    let mut saw_red_copy = false;
    let mut saw_green_zlib = false;
    let mut saw_resize = false;
    let mut saw_clip = false;
    let mut saw_zlib_after_resize = false;
    let mut saw_hextile = false;
    let mut saw_zrle = false;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline
        && !(connected_name.is_some()
            && saw_red_copy
            && saw_green_zlib
            && saw_resize
            && saw_clip
            && saw_zlib_after_resize
            && saw_hextile
            && saw_zrle)
    {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), vnc_rx.recv()).await
        {
            match ev {
                VncEvent::Connected {
                    desktop_name,
                    width,
                    height,
                } => {
                    assert_eq!((width, height), (8, 8));
                    connected_name = Some(desktop_name);
                }
                VncEvent::ServerClipboard(s) => {
                    assert_eq!(s, "remote-clip");
                    saw_clip = true;
                }
                VncEvent::Frame(frame) => {
                    // The next update is only requested once the frame is acknowledged.
                    frame.mark_presented();
                    let rgba = frame.rgba();
                    if frame.width == 8 && frame.height == 8 {
                        // Pixel (0,0) Raw Red with alpha=255
                        if rgba[0..4] == [255, 0, 0, 255]
                            // Pixel (4,0) CopyRect Red with alpha=255
                            && rgba[4 * 4..4 * 4 + 4] == [255, 0, 0, 255]
                        {
                            saw_red_copy = true;
                        }
                        // Pixel (0,4) Zlib Green with alpha=255
                        let row4_off = 4 * 8 * 4;
                        if rgba[row4_off..row4_off + 4] == [0, 255, 0, 255] {
                            saw_green_zlib = true;
                        }
                    } else if frame.width == 16 && frame.height == 12 {
                        assert_eq!(rgba.len(), 16 * 12 * 4);
                        assert_eq!(rgba[3], 255);
                        saw_resize = true;
                        let px = |x: usize, y: usize| {
                            let off = (y * 16 + x) * 4;
                            [rgba[off], rgba[off + 1], rgba[off + 2], rgba[off + 3]]
                        };
                        // Zlib rect sent after the resize, on the same deflate stream.
                        if px(10, 10) == [0, 0, 255, 255] && px(11, 11) == [0, 0, 255, 255] {
                            saw_zlib_after_resize = true;
                        }
                        if px(0, 0) == [9, 8, 7, 255] && px(3, 3) == [50, 60, 70, 255] {
                            saw_hextile = true;
                        }
                        if px(4, 4) == [1, 2, 3, 255] && px(7, 7) == [1, 2, 3, 255] {
                            saw_zrle = true;
                        }
                    }
                }
                VncEvent::Error(e) => panic!("VNC error: {e}"),
                VncEvent::Disconnected(_) => {}
            }
        }
    }

    assert_eq!(connected_name.as_deref(), Some("Glyph-Mock-VNC"));
    assert!(saw_red_copy, "Missing Raw + CopyRect frame");
    assert!(saw_green_zlib, "Missing Zlib green rect");
    assert!(saw_resize, "Missing DesktopSize 16x12 resize");
    assert!(saw_clip, "Missing ServerCutText");
    assert!(
        saw_zlib_after_resize,
        "Zlib rect after the resize was not decoded (deflate stream must survive a resize)"
    );
    assert!(saw_hextile, "Missing Hextile rect");
    assert!(saw_zrle, "Missing ZRLE rect");

    tokio::time::sleep(Duration::from_millis(100)).await;
    let recorded = input_log.lock().await;
    assert!(recorded.contains(&MockInputEvent::Pointer {
        mask: 1,
        x: 2,
        y: 3
    }));
    assert!(recorded.contains(&MockInputEvent::Key {
        down: true,
        keysym: b'g' as u32
    }));
    assert!(recorded.contains(&MockInputEvent::CutText("hello-from-glyph".into())));
    // Each wheel click is a press of button 5 followed by its release, with the held
    // left button kept in the mask.
    let wheel: Vec<u8> = recorded
        .iter()
        .filter_map(|ev| match ev {
            MockInputEvent::Pointer { mask, x: 5, y: 6 } => Some(*mask),
            _ => None,
        })
        .collect();
    assert_eq!(wheel, vec![0x11, 0x01, 0x11, 0x01]);
    drop(recorded);

    vnc_handle.disconnect();
    ssh_session.disconnect().await;
    ssh_task.abort();
    vnc_task.abort();
}

// ── Hostile and silent servers (no SSH involved) ──────────────────────────────

/// Server side of a no-authentication RFB 3.8 handshake announcing a `w` x `h` screen.
/// Returns after the client's SetPixelFormat, SetEncodings and first update request.
async fn serve_handshake(sock: &mut tokio::io::DuplexStream, w: u16, h: u16) {
    sock.write_all(b"RFB 003.008\n").await.unwrap();
    let mut cli_ver = [0u8; 12];
    sock.read_exact(&mut cli_ver).await.unwrap();
    assert_eq!(&cli_ver, b"RFB 003.008\n");
    sock.write_all(&[1u8, 1u8]).await.unwrap();
    assert_eq!(sock.read_u8().await.unwrap(), 1);
    sock.write_all(&0u32.to_be_bytes()).await.unwrap();
    let _shared = sock.read_u8().await.unwrap();

    let mut init = Vec::new();
    init.extend_from_slice(&w.to_be_bytes());
    init.extend_from_slice(&h.to_be_bytes());
    init.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0]);
    init.extend_from_slice(&4u32.to_be_bytes());
    init.extend_from_slice(b"evil");
    // The client may already have given up on the announced size.
    let _ = sock.write_all(&init).await;

    let mut set_pf = [0u8; 20];
    if sock.read_exact(&mut set_pf).await.is_err() {
        return;
    }
    let mut enc_head = [0u8; 4];
    sock.read_exact(&mut enc_head).await.unwrap();
    assert_eq!(enc_head[0], 2);
    let count = u16::from_be_bytes([enc_head[2], enc_head[3]]) as usize;
    let mut encs = vec![0u8; count * 4];
    sock.read_exact(&mut encs).await.unwrap();
    let offered: Vec<i32> = encs
        .chunks(4)
        .map(|c| i32::from_be_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    assert!(offered.contains(&16), "ZRLE not offered: {offered:?}");
    assert!(offered.contains(&5), "Hextile not offered: {offered:?}");
    let mut req = [0u8; 10];
    sock.read_exact(&mut req).await.unwrap();
    assert_eq!(req[0], 3);
}

fn rect_header(x: u16, y: u16, w: u16, h: u16, enc: i32) -> Vec<u8> {
    let mut upd = vec![0u8, 0];
    upd.extend_from_slice(&1u16.to_be_bytes());
    for v in [x, y, w, h] {
        upd.extend_from_slice(&v.to_be_bytes());
    }
    upd.extend_from_slice(&enc.to_be_bytes());
    upd
}

/// Connects to a server that sends `payload` right after an 8x8 handshake and returns the
/// events seen until the client gives up on the connection.
async fn events_after_hostile_payload(payload: Vec<u8>) -> Vec<VncEvent> {
    let (client, mut server) = tokio::io::duplex(1 << 20);
    let server_task = tokio::spawn(async move {
        serve_handshake(&mut server, 8, 8).await;
        let _ = server.write_all(&payload).await;
        // Keep the socket open: the client must stop on its own, not because of EOF.
        let mut sink = [0u8; 64];
        while matches!(server.read(&mut sink).await, Ok(n) if n > 0) {}
    });

    let (tx, mut rx) = mpsc::unbounded_channel();
    let _handle = connect_vnc_stream(client, None, tx).await.unwrap();
    let mut events = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Some(ev)) => {
                let done = matches!(ev, VncEvent::Disconnected(_));
                if let VncEvent::Frame(frame) = &ev {
                    frame.mark_presented();
                }
                events.push(ev);
                if done {
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => panic!("client kept waiting on a hostile payload; events: {events:?}"),
        }
    }
    server_task.abort();
    events
}

fn first_error(events: &[VncEvent]) -> String {
    events
        .iter()
        .find_map(|ev| match ev {
            VncEvent::Error(e) => Some(e.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no error event in {events:?}"))
}

#[tokio::test]
async fn oversized_server_init_is_refused_before_allocating() {
    let (client, mut server) = tokio::io::duplex(1 << 16);
    let server_task = tokio::spawn(async move {
        serve_handshake(&mut server, 65535, 65535).await;
    });
    let (tx, _rx) = mpsc::unbounded_channel();
    let err = connect_vnc_stream(client, None, tx).await.unwrap_err();
    assert!(err.to_string().contains("65535x65535"), "{err}");
    server_task.abort();
}

#[tokio::test]
async fn rectangle_outside_the_framebuffer_ends_the_session_with_an_error() {
    // 65535 x 65535 raw rectangle on an 8x8 screen: about 17 GB if it were allocated.
    let events = events_after_hostile_payload(rect_header(0, 0, 65535, 65535, 0)).await;
    assert!(first_error(&events).contains("outside the 8x8 screen"));
    assert!(matches!(events.last(), Some(VncEvent::Disconnected(_))));

    // In range in each dimension but hanging over the edge.
    let events = events_after_hostile_payload(rect_header(4, 4, 8, 2, 0)).await;
    assert!(first_error(&events).contains("outside the 8x8 screen"));
}

#[tokio::test]
async fn copyrect_source_outside_the_framebuffer_is_refused() {
    let mut payload = rect_header(0, 0, 4, 4, 1);
    payload.extend_from_slice(&60000u16.to_be_bytes());
    payload.extend_from_slice(&60000u16.to_be_bytes());
    let events = events_after_hostile_payload(payload).await;
    assert!(first_error(&events).contains("CopyRect source"));
}

#[tokio::test]
async fn huge_compressed_length_is_refused() {
    for encoding in [6, 16] {
        let mut payload = rect_header(0, 0, 4, 4, encoding);
        payload.extend_from_slice(&u32::MAX.to_be_bytes());
        let events = events_after_hostile_payload(payload).await;
        assert!(
            first_error(&events).contains("compressed bytes"),
            "encoding {encoding}"
        );
    }
}

#[tokio::test]
async fn oversized_desktop_resize_is_refused() {
    let events = events_after_hostile_payload(rect_header(0, 0, 65535, 65535, -223)).await;
    assert!(first_error(&events).contains("65535x65535"));
}

#[tokio::test]
async fn unsupported_encoding_is_reported() {
    let events = events_after_hostile_payload(rect_header(0, 0, 4, 4, 7)).await;
    assert!(first_error(&events).contains("Unsupported VNC rectangle encoding: 7"));
}

#[tokio::test]
async fn oversized_cut_text_is_truncated_and_the_stream_stays_in_sync() {
    let (client, mut server) = tokio::io::duplex(1 << 16);
    let total = 3 * 1024 * 1024usize;
    let server_task = tokio::spawn(async move {
        serve_handshake(&mut server, 2, 1).await;
        let mut cut = vec![3u8, 0, 0, 0];
        cut.extend_from_slice(&(total as u32).to_be_bytes());
        server.write_all(&cut).await.unwrap();
        let chunk = vec![b'a'; 64 * 1024];
        let mut sent = 0;
        while sent < total {
            let n = chunk.len().min(total - sent);
            server.write_all(&chunk[..n]).await.unwrap();
            sent += n;
        }
        // A raw update right behind it shows the client skipped exactly the right amount.
        let mut upd = rect_header(0, 0, 2, 1, 0);
        upd.extend_from_slice(&[1, 2, 3, 0, 4, 5, 6, 0]);
        server.write_all(&upd).await.unwrap();
        let mut sink = [0u8; 64];
        while matches!(server.read(&mut sink).await, Ok(n) if n > 0) {}
    });

    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = connect_vnc_stream(client, None, tx).await.unwrap();
    let mut clip_len = None;
    let mut frame_ok = false;
    while !(clip_len.is_some() && frame_ok) {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timed out")
            .expect("event stream ended")
        {
            VncEvent::ServerClipboard(text) => clip_len = Some(text.len()),
            VncEvent::Frame(frame) => {
                frame.mark_presented();
                frame_ok = frame.rgba() == [1, 2, 3, 255, 4, 5, 6, 255];
            }
            VncEvent::Error(e) => panic!("unexpected error: {e}"),
            VncEvent::Disconnected(r) => panic!("unexpected disconnect: {r}"),
            VncEvent::Connected { .. } => {}
        }
    }
    assert_eq!(clip_len, Some(1024 * 1024));
    handle.disconnect();
    server_task.abort();
}

#[tokio::test]
async fn silent_endpoint_fails_the_handshake_instead_of_hanging() {
    let (client, _server_kept_open) = tokio::io::duplex(1024);
    let (tx, _rx) = mpsc::unbounded_channel();
    let started = std::time::Instant::now();
    let err = connect_vnc_stream_with_timeout(client, None, tx, Duration::from_millis(200))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("did not complete the handshake"),
        "{err}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn next_update_is_requested_only_after_the_frame_is_presented() {
    let (client, mut server) = tokio::io::duplex(1 << 16);
    let (req_tx, mut req_rx) = mpsc::unbounded_channel::<u8>();
    let server_task = tokio::spawn(async move {
        serve_handshake(&mut server, 2, 1).await;
        let mut upd = rect_header(0, 0, 2, 1, 0);
        upd.extend_from_slice(&[1, 1, 1, 0, 2, 2, 2, 0]);
        server.write_all(&upd).await.unwrap();
        // Report every further update request (message type 3) and its incremental flag.
        while let Ok(kind) = server.read_u8().await {
            assert_eq!(kind, 3, "only update requests are expected here");
            let mut rest = [0u8; 9];
            if server.read_exact(&mut rest).await.is_err() {
                break;
            }
            let _ = req_tx.send(rest[0]);
        }
    });

    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = connect_vnc_stream(client, None, tx).await.unwrap();
    let frame = loop {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out")
            .expect("event stream ended")
        {
            VncEvent::Frame(frame) => break frame,
            VncEvent::Connected { .. } => {}
            other => panic!("unexpected event {other:?}"),
        }
    };

    // Until the UI takes the frame, the client must not ask for more.
    assert!(
        tokio::time::timeout(Duration::from_millis(300), req_rx.recv())
            .await
            .is_err(),
        "client requested another update before the frame was presented"
    );
    frame.mark_presented();
    frame.mark_presented(); // idempotent
    let incremental = tokio::time::timeout(Duration::from_secs(5), req_rx.recv())
        .await
        .expect("no update request after presenting the frame")
        .unwrap();
    assert_eq!(incremental, 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), req_rx.recv())
            .await
            .is_err(),
        "presenting one frame must request exactly one update"
    );

    handle.disconnect();
    server_task.abort();
}

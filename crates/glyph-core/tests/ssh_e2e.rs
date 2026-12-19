use glyph_core::containers::ContainerAction;
use glyph_core::models::{
    AuthMethod, ConnectionConfig, HostKeyStatus, KnockProtocol, PortKnockStep, ServerConfigInput,
};
use glyph_core::sftp::{SftpProgress, PARTIAL_FILE_MARKER};
use glyph_core::ssh::{
    AuthChallengeError, AuthPrompt, AuthPromptItem, ConnectPrompts, ExecError, ExecOptions,
    HostKeyPrompt, SessionEvent, ShellEvent, SshSession,
};
use glyph_core::tunnels::TunnelDirection;
use glyph_core::vault::VaultManager;
use russh::keys::ssh_key::{getrandom::SysRng, rand_core::UnwrapErr};
use russh::keys::{Algorithm, HashAlg, PrivateKey, PublicKey};
use russh::server::{self, Auth, ChannelOpenHandle, Config, Handler, Msg, Session};
use russh::{Channel, ChannelId, MethodKind, MethodSet, Pty};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, Status, StatusCode, Version,
};
use russh_sftp::server::{Handler as SftpHandler, StatusReply};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

// ── Real Loopback SFTP Server Handler backed by temp filesystem ───────────────

enum OpenFileState {
    File(std::fs::File),
    DirRead {
        entries: Vec<(String, FileAttributes)>,
        done: bool,
    },
}

struct TempSftpServer {
    root: PathBuf,
    handles: HashMap<String, OpenFileState>,
    next_id: u64,
    /// Behave like OpenSSH's sftp-server: SSH_FXP_RENAME fails if the target exists.
    refuse_rename_over: bool,
}

impl TempSftpServer {
    fn new(root: PathBuf, refuse_rename_over: bool) -> Self {
        Self {
            root,
            handles: HashMap::new(),
            next_id: 1,
            refuse_rename_over,
        }
    }

    fn resolve(&self, remote: &str) -> PathBuf {
        let rel = remote.trim_start_matches('/');
        if rel.is_empty() || rel == "." {
            return self.root.clone();
        }
        let mut out = self.root.clone();
        for comp in rel.split('/').filter(|s| !s.is_empty() && *s != ".") {
            if comp != ".." {
                out.push(comp);
            }
        }
        out
    }

    fn metadata_attrs(meta: &fs::Metadata) -> FileAttributes {
        FileAttributes {
            size: Some(meta.len()),
            permissions: Some(if meta.is_dir() { 0o040755 } else { 0o100644 }),
            mtime: Some(1_700_000_000),
            atime: Some(1_700_000_000),
            ..Default::default()
        }
    }

    fn ok_status(id: u32) -> Status {
        Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "Ok".into(),
            language_tag: "en-US".into(),
        }
    }
}

impl SftpHandler for TempSftpServer {
    type Error = StatusReply;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported.into()
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let clean = if path.trim().is_empty() || path == "." {
            "/".to_string()
        } else if path.starts_with('/') {
            path
        } else {
            format!("/{path}")
        };
        Ok(Name {
            id,
            files: vec![File::dummy(clean)],
        })
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        let target = self.resolve(&path);
        let rd = fs::read_dir(&target).map_err(|_| StatusCode::NoSuchFile)?;
        let mut entries = Vec::new();
        for item in rd.flatten() {
            if let Ok(meta) = item.metadata() {
                entries.push((
                    item.file_name().to_string_lossy().to_string(),
                    Self::metadata_attrs(&meta),
                ));
            }
        }
        let handle = format!("dir-{}", self.next_id);
        self.next_id += 1;
        self.handles.insert(
            handle.clone(),
            OpenFileState::DirRead {
                entries,
                done: false,
            },
        );
        Ok(Handle { id, handle })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, Self::Error> {
        let Some(OpenFileState::DirRead { entries, done }) = self.handles.get_mut(&handle) else {
            return Err(StatusCode::Failure.into());
        };
        if *done {
            return Err(StatusCode::Eof.into());
        }
        *done = true;
        let files = entries
            .iter()
            .map(|(n, a)| File::new(n, a.clone()))
            .collect();
        Ok(Name { id, files })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        let meta = fs::metadata(self.resolve(&path)).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Attrs {
            id,
            attrs: Self::metadata_attrs(&meta),
        })
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        self.stat(id, path).await
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        if !self.resolve(&path).exists() {
            return Err(StatusCode::NoSuchFile.into());
        }
        Ok(Self::ok_status(id))
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        fs::create_dir_all(self.resolve(&path)).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        fs::remove_dir(self.resolve(&path)).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn remove(&mut self, id: u32, filename: String) -> Result<Status, Self::Error> {
        fs::remove_file(self.resolve(&filename)).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(Self::ok_status(id))
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: String,
        newpath: String,
    ) -> Result<Status, Self::Error> {
        let target = self.resolve(&newpath);
        if self.refuse_rename_over && target.exists() {
            return Err(StatusCode::Failure.into());
        }
        fs::rename(self.resolve(&oldpath), target).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let path = self.resolve(&filename);
        if pflags.contains(OpenFlags::CREATE) {
            if let Some(p) = path.parent() {
                let _ = fs::create_dir_all(p);
            }
        }
        let mut opts = OpenOptions::new();
        opts.read(pflags.contains(OpenFlags::READ) || !pflags.contains(OpenFlags::WRITE))
            .write(pflags.contains(OpenFlags::WRITE) || pflags.contains(OpenFlags::CREATE))
            .create(pflags.contains(OpenFlags::CREATE))
            .truncate(pflags.contains(OpenFlags::TRUNCATE))
            .append(pflags.contains(OpenFlags::APPEND));

        let file = opts.open(&path).map_err(|_| StatusCode::NoSuchFile)?;
        let handle = format!("file-{}", self.next_id);
        self.next_id += 1;
        self.handles
            .insert(handle.clone(), OpenFileState::File(file));
        Ok(Handle { id, handle })
    }

    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let Some(OpenFileState::File(file)) = self.handles.get_mut(&handle) else {
            return Err(StatusCode::Failure.into());
        };
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        let mut buf = vec![0u8; len as usize];
        let n = file.read(&mut buf).map_err(|_| StatusCode::Failure)?;
        if n == 0 {
            return Err(StatusCode::Eof.into());
        }
        buf.truncate(n);
        Ok(Data { id, data: buf })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        let Some(OpenFileState::File(file)) = self.handles.get_mut(&handle) else {
            return Err(StatusCode::Failure.into());
        };
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        file.write_all(&data).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
        self.handles.remove(&handle);
        Ok(Self::ok_status(id))
    }
}

// ── Loopback SSH Server Handler ───────────────────────────────────────────────

/// Switches that make the mock server misbehave in the ways real servers do.
#[derive(Default)]
struct MockOptions {
    /// SFTP rename refuses to overwrite, as OpenSSH's sftp-server does.
    refuse_rename_over: bool,
    /// PAM-with-TOTP behaviour: plain password auth is refused and keyboard-interactive
    /// asks for the password and this one-time code.
    otp_code: Option<&'static str>,
    /// Every set of keyboard-interactive answers the server received.
    ki_answers: std::sync::Mutex<Vec<Vec<String>>>,
}

struct MockSshServerHandler {
    sftp_root: PathBuf,
    authorized_keys: Arc<Mutex<Vec<String>>>,
    channels: HashMap<ChannelId, Channel<Msg>>,
    shell_channels: std::collections::HashSet<ChannelId>,
    /// Stops the `glyph-test flood` writer once its channel is closed, so it
    /// does not keep filling the session's event queue for the rest of a test.
    floods: HashMap<ChannelId, CancellationToken>,
    opts: Arc<MockOptions>,
}

/// Split `'a' 'b'` (as produced by the client's POSIX quoting) into its arguments.
fn split_quoted_args(args: &str) -> Vec<String> {
    args.trim()
        .trim_start_matches('\'')
        .trim_end_matches('\'')
        .split("' '")
        .map(str::to_string)
        .collect()
}

impl Handler for MockSshServerHandler {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if self.opts.otp_code.is_some() {
            return Ok(Auth::Reject {
                proceed_with_methods: Some(MethodSet::from(&[MethodKind::KeyboardInteractive][..])),
                partial_success: false,
            });
        }
        if user == "tester" && password == "secret-pass" {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        user: &str,
        _submethods: &str,
        response: Option<server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        let Some(code) = self.opts.otp_code else {
            return Ok(Auth::reject());
        };
        let Some(response) = response else {
            return Ok(Auth::Partial {
                name: "".into(),
                instructions: "".into(),
                prompts: vec![
                    ("Password: ".into(), false),
                    ("Verification code: ".into(), true),
                ]
                .into(),
            });
        };
        let answers: Vec<String> = response
            .map(|b| String::from_utf8_lossy(&b).to_string())
            .collect();
        self.opts.ki_answers.lock().unwrap().push(answers.clone());
        if user == "tester" && answers == ["secret-pass", code] {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if user != "tester" {
            return Ok(Auth::reject());
        }
        let offered_fp = key.public_key.fingerprint(HashAlg::Sha256).to_string();
        let keys = self.authorized_keys.lock().await;
        for line in keys.iter() {
            if let Ok(pk) = PublicKey::from_openssh(line) {
                if pk.fingerprint(HashAlg::Sha256).to_string() == offered_fp {
                    return Ok(Auth::Accept);
                }
            }
        }
        Ok(Auth::reject())
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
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
        let addr = format!("{host_to_connect}:{port_to_connect}");
        match tokio::net::TcpStream::connect(&addr).await {
            Ok(mut target) => {
                reply.accept().await;
                tokio::spawn(async move {
                    let mut stream = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut target).await;
                });
            }
            Err(_) => {
                reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
            }
        }
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.shell_channels.insert(channel);
        session.channel_success(channel)?;
        // Replies from inside a handler go through `session` (buffered, never
        // blocks). Awaiting `session.handle()` here could deadlock: the handler
        // runs inside the session loop, which is the only thing that drains the
        // handle's bounded queue.
        let _ = session.data(channel, "PTY_READY\r\n");
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.shell_channels.contains(&channel) {
            let _ = session.data(channel, data.to_vec());
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(tok) = self.floods.remove(&channel) {
            tok.cancel();
        }
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(tok) = self.floods.remove(&channel) {
            tok.cancel();
        }
        self.shell_channels.remove(&channel);
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        let cmd = String::from_utf8_lossy(data).to_string();
        let mut exit_status = 0u32;

        // Replies go through `session` (buffered, never blocks) rather than an
        // awaited `session.handle()`: this handler runs inside the session loop,
        // which is the only thing draining the handle's bounded queue, so a full
        // queue would deadlock it.
        if cmd == "glyph-test hang" {
            // Like `tail -f`: accepted, then silence. No exit status, no EOF, no close.
            return Ok(());
        } else if cmd == "glyph-test flood" {
            // Like `yes`: output until the client closes the channel. The writer
            // runs in its own task and stops when `channel_close`/`channel_eof`
            // cancels it; otherwise it would keep the session queue full for the
            // rest of the test.
            let handle = session.handle();
            let tok = CancellationToken::new();
            self.floods.insert(channel, tok.clone());
            tokio::spawn(async move {
                let chunk = vec![b'y'; 16 * 1024];
                loop {
                    tokio::select! {
                        _ = tok.cancelled() => break,
                        r = handle.data(channel, chunk.clone()) => if r.is_err() { break },
                    }
                }
            });
            return Ok(());
        } else if cmd == "glyph-test drop-connection" {
            // Ends the whole SSH session abruptly, like a network drop.
            return Err(russh::Error::Disconnect);
        } else if cmd == "glyph-test fail" {
            let _ = session.data(channel, "partial out\n");
            let _ = session.extended_data(channel, 1, "boom: no such thing\n");
            exit_status = 3;
        } else if cmd == "glyph-test both" {
            let _ = session.data(channel, "to-stdout\n");
            let _ = session.extended_data(channel, 1, "to-stderr\n");
        } else if let Some(args) = cmd.strip_prefix("cp -r -- ") {
            let parts = split_quoted_args(args);
            let src = self.sftp_root.join(parts[0].trim_start_matches('/'));
            let dst = self.sftp_root.join(parts[1].trim_start_matches('/'));
            if fs::copy(&src, &dst).is_err() {
                let msg = format!(
                    "cp: cannot stat '{}': No such file or directory\n",
                    parts[0]
                );
                let _ = session.extended_data(channel, 1, msg);
                exit_status = 1;
            }
        } else if cmd.starts_with("docker restart error-pages") {
            // Docker echoes the name it was given on success.
            let _ = session.data(channel, "error-pages\n");
        } else if cmd.starts_with("docker stop ghost") {
            let _ = session.extended_data(
                channel,
                1,
                "Error response from daemon: No such container: ghost\n",
            );
            exit_status = 1;
        } else if cmd.contains("/etc/os-release") {
            let _ = session.data(channel, "ubuntu\n");
        } else if cmd.contains("authorized_keys") {
            if let Some(idx) = cmd.find("ssh-") {
                let tail = &cmd[idx..];
                if let Some(end) = tail.find('\'') {
                    let pubkey = tail[..end].replace("'\\''", "'");
                    self.authorized_keys.lock().await.push(pubkey);
                }
            }
        } else if cmd.contains("command -v docker") {
            let _ = session.data(channel, "docker\n");
        } else if cmd.contains("docker ps -a") {
            let _ = session.data(
                channel,
                "{\"id\":\"c1\",\"image\":\"nginx:alpine\",\"name\":\"web\",\"status\":\"Up 2h\",\"state\":\"running\"}\n",
            );
        } else if cmd.contains("docker restart c1") {
            let _ = session.data(channel, "c1\n");
        } else if cmd.starts_with("echo ") {
            let rest = cmd.trim_start_matches("echo ").trim();
            let _ = session.data(channel, format!("{rest}\n"));
        } else if let Some(arg) = cmd.strip_prefix("rm -rf -- ") {
            // Simple recursive cleanup under temp root
            let unquoted = arg.trim().trim_matches('\'');
            if unquoted.contains("locked") {
                let msg = format!("rm: cannot remove '{unquoted}': Permission denied\n");
                let _ = session.extended_data(channel, 1, msg);
                exit_status = 1;
            } else {
                let rel = unquoted.trim_start_matches('/');
                let target = self.sftp_root.join(rel);
                let _ = fs::remove_dir_all(target);
            }
        }

        let _ = session.exit_status_request(channel, exit_status);
        let _ = session.eof(channel);
        let _ = session.close(channel);
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name == "sftp" {
            if let Some(ch) = self.channels.remove(&channel) {
                session.channel_success(channel)?;
                let root = self.sftp_root.clone();
                let refuse_rename_over = self.opts.refuse_rename_over;
                tokio::spawn(async move {
                    russh_sftp::server::run(
                        ch.into_stream(),
                        TempSftpServer::new(root, refuse_rename_over),
                    )
                    .await;
                });
                return Ok(());
            }
        }
        session.channel_failure(channel)?;
        Ok(())
    }
}

async fn spawn_mock_ssh_server(
    sftp_root: PathBuf,
    authorized_keys: Arc<Mutex<Vec<String>>>,
) -> (SocketAddr, String, tokio::task::JoinHandle<()>) {
    spawn_mock_ssh_server_with(sftp_root, authorized_keys, Arc::new(MockOptions::default())).await
}

async fn spawn_mock_ssh_server_with(
    sftp_root: PathBuf,
    authorized_keys: Arc<Mutex<Vec<String>>>,
    opts: Arc<MockOptions>,
) -> (SocketAddr, String, tokio::task::JoinHandle<()>) {
    let host_key = PrivateKey::random(&mut UnwrapErr(SysRng), Algorithm::Ed25519).unwrap();
    let expected_fp = host_key
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string();

    let cfg = Arc::new(Config {
        keys: vec![host_key],
        auth_rejection_time: Duration::from_millis(10),
        auth_rejection_time_initial: Some(Duration::from_millis(0)),
        ..Default::default()
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let join = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let cfg_c = Arc::clone(&cfg);
            let root_c = sftp_root.clone();
            let ak_c = Arc::clone(&authorized_keys);
            let opts_c = Arc::clone(&opts);
            tokio::spawn(async move {
                let handler = MockSshServerHandler {
                    sftp_root: root_c,
                    authorized_keys: ak_c,
                    channels: HashMap::new(),
                    shell_channels: std::collections::HashSet::new(),
                    floods: HashMap::new(),
                    opts: opts_c,
                };
                if let Ok(sess) = server::run_stream(cfg_c, stream, handler).await {
                    let _ = sess.await;
                }
            });
        }
    });

    (addr, expected_fp, join)
}

#[tokio::test]
async fn full_loopback_ssh_tofu_keygen_pty_sftp_tunnel_and_containers_e2e() {
    let base_dir = std::env::temp_dir().join(format!("glyph_ssh_e2e_{}", Uuid::new_v4()));
    let sftp_root = base_dir.join("remote_fs");
    let local_stage = base_dir.join("local");
    fs::create_dir_all(&sftp_root).unwrap();
    fs::create_dir_all(&local_stage).unwrap();

    let authorized_keys = Arc::new(Mutex::new(Vec::new()));
    let (ssh_addr, host_fp, server_task) =
        spawn_mock_ssh_server(sftp_root.clone(), Arc::clone(&authorized_keys)).await;

    // Also start a real TCP echo backend on 127.0.0.1:0 for Local Tunnel (-L) test
    let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo_listener.local_addr().unwrap().port();
    let echo_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = echo_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let _ = sock.write_all(b"ECHO:").await;
                    let _ = sock.write_all(&buf[..n]).await;
                }
            });
        }
    });

    let mut vault = VaultManager::open_for_test(base_dir.join("vault"), [42u8; 32]).unwrap();
    let key_summary = vault
        .generate_ssh_key(
            "e2e-ed25519",
            glyph_core::models::SshKeyAlgorithm::Ed25519,
            None,
        )
        .unwrap();

    // 1. Verify TOFU unknown rejection first
    {
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
        let (hk_tx, mut hk_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();
        let host_fp_expected = host_fp.clone();
        tokio::spawn(async move {
            while let Some(p) = hk_rx.recv().await {
                assert_eq!(p.fingerprint_sha256, host_fp_expected);
                assert!(p.mismatch_expected.is_none());
                let _ = p.responder.send(false);
            }
        });
        tokio::spawn(async move { while ev_rx.recv().await.is_some() {} });

        let cfg = ConnectionConfig {
            host: "127.0.0.1".into(),
            port: ssh_addr.port(),
            username: "tester".into(),
            password: Some("secret-pass".into()),
            auth_method: AuthMethod::Password,
            ..Default::default()
        };
        assert!(
            SshSession::connect(cfg, vault.known_hosts_map(), ev_tx, hk_tx)
                .await
                .is_err(),
            "Rejecting TOFU host key must abort connection"
        );
    }

    // 2. Connect accepting TOFU + password + Port Knocking, deploy Vault SSH public key
    let knock_tcp = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let knock_tcp_port = knock_tcp.local_addr().unwrap().port();
    let knock_udp = tokio::net::UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
    let knock_udp_port = knock_udp.local_addr().unwrap().port();

    let knock_task = tokio::spawn(async move {
        let tcp_res = tokio::time::timeout(Duration::from_secs(3), knock_tcp.accept()).await;
        let mut udp_buf = [0u8; 32];
        let udp_res =
            tokio::time::timeout(Duration::from_secs(3), knock_udp.recv_from(&mut udp_buf)).await;
        (tcp_res.is_ok(), udp_res.is_ok())
    });

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let (hk_tx, mut hk_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();
    tokio::spawn(async move {
        while let Some(p) = hk_rx.recv().await {
            let _ = p.responder.send(true);
        }
    });

    let cfg = ConnectionConfig {
        host: "127.0.0.1".into(),
        port: ssh_addr.port(),
        username: "tester".into(),
        password: Some("secret-pass".into()),
        auth_method: AuthMethod::Password,
        port_knock: vec![
            PortKnockStep {
                protocol: KnockProtocol::Tcp,
                port: knock_tcp_port,
                delay_ms: 20,
            },
            PortKnockStep {
                protocol: KnockProtocol::Udp,
                port: knock_udp_port,
                delay_ms: 20,
            },
        ],
        ..Default::default()
    };
    let outcome = SshSession::connect(cfg, vault.known_hosts_map(), ev_tx, hk_tx)
        .await
        .unwrap();
    let (saw_tcp_knock, saw_udp_knock) = knock_task.await.unwrap();
    assert!(
        saw_tcp_knock && saw_udp_knock,
        "Port knocking TCP & UDP must fire before SSH connect"
    );
    assert_eq!(outcome.os.as_deref(), Some("ubuntu"));
    assert_eq!(outcome.newly_trusted_hosts.len(), 1);
    for rec in &outcome.newly_trusted_hosts {
        vault
            .trust_host_key(&rec.host, rec.port, &rec.algorithm, &rec.fingerprint_sha256)
            .unwrap();
    }
    assert_eq!(
        vault.verify_host_key("127.0.0.1", ssh_addr.port(), &host_fp),
        HostKeyStatus::Trusted
    );
    // Mismatch test
    assert!(matches!(
        vault.verify_host_key("127.0.0.1", ssh_addr.port(), "SHA256:fake"),
        HostKeyStatus::Mismatch { .. }
    ));

    outcome
        .session
        .deploy_public_key(&key_summary.public_key_openssh)
        .await
        .unwrap();
    outcome.session.disconnect().await;
    while ev_rx.recv().await.is_some() {}

    // 3. Reconnect purely using the deployed Vault SSH Key + trusted known_hosts (zero prompt)
    let key_pem = vault.get_decrypted_ssh_key(&key_summary.id).unwrap();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let (hk_tx, mut hk_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();
    tokio::spawn(async move {
        if hk_rx.recv().await.is_some() {
            panic!("Trusted known_host should NOT prompt again");
        }
    });

    let key_cfg = ConnectionConfig {
        host: "127.0.0.1".into(),
        port: ssh_addr.port(),
        username: "tester".into(),
        private_key_pem: Some(key_pem),
        auth_method: AuthMethod::VaultKey,
        ..Default::default()
    };
    let session = SshSession::connect(key_cfg, vault.known_hosts_map(), ev_tx.clone(), hk_tx)
        .await
        .unwrap()
        .session;

    // 4. Test exec + PTY shell write/read/resize
    let echo_out = session.exec("echo hello_glyph_v3").await.unwrap();
    assert_eq!(echo_out.trim(), "hello_glyph_v3");

    let shell = session
        .open_shell("tab-e2e".into(), 100, 30, ev_tx.clone())
        .await
        .unwrap();
    shell.resize(120, 40);
    shell.write(b"ping_pty\r".to_vec());

    let mut shell_output = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && !shell_output.contains("ping_pty") {
        if let Ok(Some(SessionEvent::Shell(ShellEvent::Data { bytes, .. }))) =
            tokio::time::timeout(Duration::from_millis(400), ev_rx.recv()).await
        {
            shell_output.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    assert!(
        shell_output.contains("PTY_READY") && shell_output.contains("ping_pty"),
        "Unexpected PTY output: {shell_output:?}"
    );
    session.close_shell("tab-e2e").await;

    // 5. Test SFTP mkdir, write_text, read_text, readdir, rename, upload (with progress), download, delete
    session.sftp_mkdir("/proj").await.unwrap();
    session
        .sftp_write_text("/proj/hello.txt", "pure rust sftp ok\n")
        .await
        .unwrap();
    let read_back = session.sftp_read_text("/proj/hello.txt").await.unwrap();
    assert_eq!(read_back, "pure rust sftp ok\n");

    let listing = session.sftp_readdir("/proj").await.unwrap();
    assert_eq!(listing.len(), 1);
    assert_eq!(listing[0].filename, "hello.txt");

    session
        .sftp_rename("/proj/hello.txt", "/proj/renamed.txt")
        .await
        .unwrap();
    assert_eq!(
        session.sftp_read_text("/proj/renamed.txt").await.unwrap(),
        "pure rust sftp ok\n"
    );

    let local_up = local_stage.join("upload.bin");
    let payload: Vec<u8> = (0..80_000).map(|i| (i % 251) as u8).collect();
    fs::write(&local_up, &payload).unwrap();
    let (ptx, mut prx) = mpsc::unbounded_channel::<SftpProgress>();
    let uploaded = session
        .sftp_upload_file(&local_up, "/proj/upload.bin", Some(ptx))
        .await
        .unwrap();
    assert_eq!(uploaded, payload.len() as u64);
    let mut saw_progress = false;
    while let Ok(p) = prx.try_recv() {
        if p.transferred == payload.len() as u64 {
            saw_progress = true;
        }
    }
    assert!(saw_progress);

    let local_down = local_stage.join("downloaded.bin");
    let downloaded = session
        .sftp_download_file("/proj/upload.bin", &local_down, None)
        .await
        .unwrap();
    assert_eq!(downloaded, payload.len() as u64);
    assert_eq!(fs::read(&local_down).unwrap(), payload);

    session
        .sftp_delete("/proj/renamed.txt", false)
        .await
        .unwrap();
    session.sftp_delete("/proj", true).await.unwrap();

    // 6. Test Local SSH Tunnel (-L) forwarding live TCP stream
    let tunnel = session
        .start_local_tunnel(0, "127.0.0.1".into(), echo_port, "tcp".into())
        .await
        .unwrap();
    assert_eq!(tunnel.direction, TunnelDirection::Local);
    let mut cli = tokio::net::TcpStream::connect(("127.0.0.1", tunnel.local_port))
        .await
        .unwrap();
    cli.write_all(b"glyph-tunnel-test").await.unwrap();
    let mut rbuf = [0u8; 64];
    let n = cli.read(&mut rbuf).await.unwrap();
    assert_eq!(&rbuf[..n], b"ECHO:glyph-tunnel-test");
    drop(cli);

    assert_eq!(session.list_tunnels().await.len(), 1);
    session.stop_tunnel(tunnel.local_port).await.unwrap();
    assert!(session.list_tunnels().await.is_empty());

    // 6b. Test Dynamic SOCKS5 (-D) RFC 1928 proxy forwarding live TCP stream
    let socks = session.start_dynamic_socks5_tunnel(0).await.unwrap();
    assert_eq!(socks.direction, TunnelDirection::Dynamic);
    let mut s_cli = tokio::net::TcpStream::connect(("127.0.0.1", socks.local_port))
        .await
        .unwrap();
    s_cli.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut greet_ack = [0u8; 2];
    s_cli.read_exact(&mut greet_ack).await.unwrap();
    assert_eq!(greet_ack, [0x05, 0x00]);
    let port_be = echo_port.to_be_bytes();
    s_cli
        .write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, port_be[0], port_be[1]])
        .await
        .unwrap();
    let mut conn_ack = [0u8; 10];
    s_cli.read_exact(&mut conn_ack).await.unwrap();
    assert_eq!(conn_ack[1], 0x00);
    s_cli.write_all(b"glyph-socks5-test").await.unwrap();
    let n = s_cli.read(&mut rbuf).await.unwrap();
    assert_eq!(&rbuf[..n], b"ECHO:glyph-socks5-test");
    drop(s_cli);
    session.stop_tunnel(socks.local_port).await.unwrap();
    assert!(session.list_tunnels().await.is_empty());

    // 7. Test Containers command routing over SSH
    let (_raw, containers) = session.list_containers().await.unwrap();
    assert_eq!(containers.len(), 1);
    assert_eq!(containers[0].name, "web");
    session
        .container_action("c1", ContainerAction::Restart)
        .await
        .unwrap();

    session.disconnect().await;
    server_task.abort();
    echo_task.abort();
    let _ = fs::remove_dir_all(base_dir);
}

// ── Independent failure-path tests sharing one fixture ────────────────────────

struct Fixture {
    base_dir: PathBuf,
    sftp_root: PathBuf,
    local: PathBuf,
    addr: SocketAddr,
    host_fp: String,
    opts: Arc<MockOptions>,
    server_task: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn start(opts: MockOptions) -> Self {
        let base_dir = std::env::temp_dir().join(format!("glyph_ssh_e2e_{}", Uuid::new_v4()));
        let sftp_root = base_dir.join("remote_fs");
        let local = base_dir.join("local");
        fs::create_dir_all(&sftp_root).unwrap();
        fs::create_dir_all(&local).unwrap();
        let opts = Arc::new(opts);
        let (addr, host_fp, server_task) = spawn_mock_ssh_server_with(
            sftp_root.clone(),
            Arc::new(Mutex::new(Vec::new())),
            Arc::clone(&opts),
        )
        .await;
        Self {
            base_dir,
            sftp_root,
            local,
            addr,
            host_fp,
            opts,
            server_task,
        }
    }

    fn password_config(&self) -> ConnectionConfig {
        ConnectionConfig {
            host: "127.0.0.1".into(),
            port: self.addr.port(),
            username: "tester".into(),
            password: Some("secret-pass".into()),
            auth_method: AuthMethod::Password,
            ..Default::default()
        }
    }

    /// Connect with the password, trusting whatever host key is offered.
    async fn connect(&self) -> (SshSession, mpsc::UnboundedReceiver<SessionEvent>) {
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
        let session = SshSession::connect(
            self.password_config(),
            HashMap::new(),
            ev_tx,
            accept_all_host_keys(),
        )
        .await
        .unwrap()
        .session;
        (session, ev_rx)
    }

    fn remote_names(&self, dir: &str) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.sftp_root.join(dir))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server_task.abort();
        let _ = fs::remove_dir_all(&self.base_dir);
    }
}

fn accept_all_host_keys() -> mpsc::UnboundedSender<HostKeyPrompt> {
    let (hk_tx, mut hk_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();
    tokio::spawn(async move {
        while let Some(p) = hk_rx.recv().await {
            let _ = p.responder.send(true);
        }
    });
    hk_tx
}

#[tokio::test]
async fn exec_reports_exit_status_and_keeps_stderr_apart() {
    let fx = Fixture::start(MockOptions::default()).await;
    let (session, _ev) = fx.connect().await;

    let failed = session
        .exec_with("glyph-test fail", ExecOptions::default())
        .await
        .unwrap();
    assert_eq!(failed.exit_status, Some(3));
    assert!(!failed.success());
    assert_eq!(failed.stdout, "partial out\n");
    assert_eq!(failed.stderr, "boom: no such thing\n");
    assert_eq!(
        failed.failure_message(),
        "boom: no such thing (exit status 3)"
    );

    let err = session
        .exec_checked("glyph-test fail", ExecOptions::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("boom: no such thing"), "{err}");

    let both = session
        .exec_with("glyph-test both", ExecOptions::default())
        .await
        .unwrap();
    assert!(both.success());
    assert_eq!(both.stdout, "to-stdout\n");
    assert_eq!(both.stderr, "to-stderr\n");

    // The simple wrapper keeps its old contract: one string with both streams, and no
    // error for a non-zero exit.
    let merged = session.exec("glyph-test both").await.unwrap();
    assert_eq!(merged, "to-stdout\nto-stderr\n");
    let merged_fail = session.exec("glyph-test fail").await.unwrap();
    assert_eq!(merged_fail, "partial out\nboom: no such thing\n");

    session.disconnect().await;
}

#[tokio::test]
async fn exec_that_never_exits_times_out_and_frees_its_slot() {
    let fx = Fixture::start(MockOptions::default()).await;
    let (session, _ev) = fx.connect().await;

    // More hung commands than there are exec slots: if a timed-out command kept its
    // slot, the final echo would wait forever.
    for _ in 0..6 {
        let started = std::time::Instant::now();
        let err = session
            .exec_with(
                "glyph-test hang",
                ExecOptions::default().with_timeout(Some(Duration::from_millis(250))),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<ExecError>(),
                Some(ExecError::TimedOut { .. })
            ),
            "{err}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }
    let echo = tokio::time::timeout(Duration::from_secs(5), session.exec("echo still_alive"))
        .await
        .expect("exec slots must be released after a timeout")
        .unwrap();
    assert_eq!(echo.trim(), "still_alive");

    // Cancellation stops a running command the same way.
    let cancel = CancellationToken::new();
    let canceller = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        canceller.cancel();
    });
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        session.exec_with(
            "glyph-test hang",
            ExecOptions::default()
                .with_timeout(None)
                .with_cancel(cancel),
        ),
    )
    .await
    .expect("cancellation must end the command")
    .unwrap_err();
    assert!(
        matches!(
            err.downcast_ref::<ExecError>(),
            Some(ExecError::Cancelled { .. })
        ),
        "{err}"
    );

    session.disconnect().await;
}

#[tokio::test]
async fn exec_output_is_capped() {
    let fx = Fixture::start(MockOptions::default()).await;
    let (session, _ev) = fx.connect().await;

    let out = tokio::time::timeout(
        Duration::from_secs(20),
        session.exec_with(
            "glyph-test flood",
            ExecOptions::default().with_max_output_bytes(100_000),
        ),
    )
    .await
    .expect("an endless command must be stopped at the output cap")
    .unwrap();
    assert!(out.truncated);
    assert!(!out.success());
    assert_eq!(out.stdout.len(), 100_000);
    assert_eq!(out.exit_status, None);
    assert!(out
        .into_checked("Flood")
        .unwrap_err()
        .to_string()
        .contains("output limit reached"));

    // The session is still usable afterwards.
    assert_eq!(session.exec("echo ok").await.unwrap().trim(), "ok");
    session.disconnect().await;
}

#[tokio::test]
async fn changed_host_key_is_reported_as_mismatch_and_rejected() {
    let fx = Fixture::start(MockOptions::default()).await;
    let stale = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string();
    let mut known_hosts = HashMap::new();
    known_hosts.insert(format!("127.0.0.1:{}", fx.addr.port()), stale.clone());

    // The user sees the mismatch (expected vs. actual) and refuses it.
    let (ev_tx, _ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let (hk_tx, mut hk_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();
    let real_fp = fx.host_fp.clone();
    let stale_c = stale.clone();
    let prompts_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let prompts_seen_w = Arc::clone(&prompts_seen);
    tokio::spawn(async move {
        while let Some(p) = hk_rx.recv().await {
            prompts_seen_w
                .lock()
                .unwrap()
                .push((p.mismatch_expected.clone(), p.fingerprint_sha256.clone()));
            let _ = p.responder.send(false);
        }
    });
    let res = SshSession::connect(fx.password_config(), known_hosts.clone(), ev_tx, hk_tx).await;
    assert!(res.is_err(), "a changed host key must not connect");
    assert_eq!(
        *prompts_seen.lock().unwrap(),
        vec![(Some(stale_c), real_fp)],
        "exactly one prompt, showing the expected and the actual fingerprint"
    );

    // With nobody listening for the prompt at all, the connection is refused too.
    let (ev_tx, _ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let (hk_tx, hk_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();
    drop(hk_rx);
    assert!(
        SshSession::connect(fx.password_config(), known_hosts, ev_tx, hk_tx)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn cancelled_or_failed_overwrite_keeps_the_original_file() {
    // Run against both rename behaviours: servers that replace on rename, and
    // OpenSSH-style servers that refuse.
    for refuse_rename_over in [false, true] {
        let fx = Fixture::start(MockOptions {
            refuse_rename_over,
            ..Default::default()
        })
        .await;
        let (session, _ev) = fx.connect().await;
        fs::create_dir_all(fx.sftp_root.join("data")).unwrap();
        fs::write(fx.sftp_root.join("data/report.bin"), b"ORIGINAL CONTENT").unwrap();

        let payload: Vec<u8> = (0..600_000).map(|i| (i % 251) as u8).collect();
        let local_up = fx.local.join("report.bin");
        fs::write(&local_up, &payload).unwrap();

        // Cancel as soon as the first chunk has been written to the server.
        let cancel = CancellationToken::new();
        let (ptx, mut prx) = mpsc::unbounded_channel::<SftpProgress>();
        let canceller = cancel.clone();
        tokio::spawn(async move {
            if prx.recv().await.is_some() {
                canceller.cancel();
            }
            while prx.recv().await.is_some() {}
        });
        let err = session
            .sftp_upload_file_with_cancel(
                &local_up,
                "/data/report.bin",
                "t1".into(),
                Some(ptx),
                Some(cancel),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert_eq!(
            fs::read(fx.sftp_root.join("data/report.bin")).unwrap(),
            b"ORIGINAL CONTENT",
            "a cancelled upload must leave the file it was replacing intact (refuse_rename_over={refuse_rename_over})"
        );
        assert_eq!(
            fx.remote_names("data"),
            ["report.bin"],
            "no partial file left behind"
        );

        // A cancelled upload to a name that did not exist leaves nothing behind.
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(session
            .sftp_upload_file_with_cancel(
                &local_up,
                "/data/new.bin",
                "t2".into(),
                None,
                Some(cancel)
            )
            .await
            .is_err());
        assert_eq!(fx.remote_names("data"), ["report.bin"]);

        // A completed upload replaces the file and cleans up after itself.
        let sent = session
            .sftp_upload_file(&local_up, "/data/report.bin", None)
            .await
            .unwrap();
        assert_eq!(sent, payload.len() as u64);
        assert_eq!(
            fs::read(fx.sftp_root.join("data/report.bin")).unwrap(),
            payload
        );
        assert_eq!(fx.remote_names("data"), ["report.bin"]);

        // Downloads behave the same way on the local side: a cancelled download keeps
        // the local file it would have replaced and leaves no partial file.
        let local_down = fx.local.join("existing.bin");
        fs::write(&local_down, b"LOCAL ORIGINAL").unwrap();
        let cancel = CancellationToken::new();
        let (ptx, mut prx) = mpsc::unbounded_channel::<SftpProgress>();
        let canceller = cancel.clone();
        tokio::spawn(async move {
            if prx.recv().await.is_some() {
                canceller.cancel();
            }
            while prx.recv().await.is_some() {}
        });
        assert!(session
            .sftp_download_file_with_cancel(
                "/data/report.bin",
                &local_down,
                "t3".into(),
                Some(ptx),
                Some(cancel),
            )
            .await
            .is_err());
        assert_eq!(fs::read(&local_down).unwrap(), b"LOCAL ORIGINAL");
        let mut local_names: Vec<String> = fs::read_dir(&fx.local)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        local_names.sort();
        assert_eq!(local_names, ["existing.bin", "report.bin"]);
        let got = session
            .sftp_download_file("/data/report.bin", &local_down, None)
            .await
            .unwrap();
        assert_eq!(got, payload.len() as u64);
        assert_eq!(fs::read(&local_down).unwrap(), payload);

        // Editor save: replaces an existing file, and creates a missing one.
        session
            .sftp_write_text("/data/report.bin", "edited\n")
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(fx.sftp_root.join("data/report.bin")).unwrap(),
            "edited\n"
        );
        session
            .sftp_write_text("/data/notes.txt", "first\n")
            .await
            .unwrap();
        assert_eq!(fx.remote_names("data"), ["notes.txt", "report.bin"]);
        assert!(!fx
            .remote_names("data")
            .iter()
            .any(|n| n.contains(PARTIAL_FILE_MARKER)));

        // "New file" refuses to empty an existing file.
        assert!(session
            .sftp_create_empty_file("/data/notes.txt")
            .await
            .is_err());
        assert_eq!(
            fs::read_to_string(fx.sftp_root.join("data/notes.txt")).unwrap(),
            "first\n"
        );
        session
            .sftp_create_empty_file("/data/empty.txt")
            .await
            .unwrap();
        assert_eq!(fs::read(fx.sftp_root.join("data/empty.txt")).unwrap(), b"");

        session.disconnect().await;
    }
}

#[tokio::test]
async fn remote_copy_and_recursive_delete_report_failure() {
    let fx = Fixture::start(MockOptions::default()).await;
    let (session, _ev) = fx.connect().await;
    fs::write(fx.sftp_root.join("a.txt"), b"alpha").unwrap();

    session.sftp_copy("/a.txt", "/b.txt").await.unwrap();
    assert_eq!(fs::read(fx.sftp_root.join("b.txt")).unwrap(), b"alpha");

    let err = session
        .sftp_copy("/missing.txt", "/c.txt")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("cannot stat"), "{err}");
    assert!(!fx.sftp_root.join("c.txt").exists());

    // A non-empty directory the shell fallback cannot remove is an error, not "deleted".
    fs::create_dir_all(fx.sftp_root.join("locked/inner")).unwrap();
    fs::write(fx.sftp_root.join("locked/inner/f"), b"x").unwrap();
    let err = session.sftp_delete("/locked", true).await.unwrap_err();
    assert!(err.to_string().contains("Permission denied"), "{err}");
    assert!(fx.sftp_root.join("locked/inner/f").exists());

    // A non-empty directory that can be removed still is.
    fs::create_dir_all(fx.sftp_root.join("tree/inner")).unwrap();
    fs::write(fx.sftp_root.join("tree/inner/f"), b"x").unwrap();
    session.sftp_delete("/tree", true).await.unwrap();
    assert!(!fx.sftp_root.join("tree").exists());

    session.disconnect().await;
}

#[tokio::test]
async fn container_actions_follow_the_exit_status() {
    let fx = Fixture::start(MockOptions::default()).await;
    let (session, _ev) = fx.connect().await;

    // Success even though the output contains the word "error".
    session
        .container_action("error-pages", ContainerAction::Restart)
        .await
        .unwrap();

    let err = session
        .container_action("ghost", ContainerAction::Stop)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("No such container: ghost"),
        "{err}"
    );

    // Never reaches the server: would be parsed by docker as an option.
    for bad in ["--all", "-a", "-t=0"] {
        let err = session
            .container_action(bad, ContainerAction::Stop)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Invalid container identifier"),
            "{err}"
        );
    }

    session.disconnect().await;
}

#[tokio::test]
async fn one_time_code_login_needs_a_prompt_channel_and_works_with_one() {
    let fx = Fixture::start(MockOptions {
        otp_code: Some("492817"),
        ..Default::default()
    })
    .await;

    // 1. No prompt channel: a specific error, and nothing was sent as the "code".
    let (ev_tx, _ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let err = SshSession::connect(
        fx.password_config(),
        HashMap::new(),
        ev_tx,
        accept_all_host_keys(),
    )
    .await
    .err()
    .expect("OTP login cannot succeed without a prompt channel");
    match err.downcast_ref::<AuthChallengeError>() {
        Some(AuthChallengeError::NeedsUser { prompts }) => {
            assert_eq!(prompts, &["Verification code: ".to_string()]);
        }
        other => panic!("expected NeedsUser, got {other:?} / {err}"),
    }
    assert!(err.to_string().contains("Verification code"), "{err}");
    assert!(
        fx.opts.ki_answers.lock().unwrap().is_empty(),
        "the password must not be sent as the answer to a verification-code prompt"
    );

    // 2. With a prompt channel the user is asked only for the code; the stored password
    //    answers the password prompt.
    let (ev_tx, _ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let (auth_tx, mut auth_rx) = mpsc::unbounded_channel::<AuthPrompt>();
    let port = fx.addr.port();
    let asked = tokio::spawn(async move {
        let p = auth_rx.recv().await.expect("an auth prompt");
        assert_eq!(p.host, "127.0.0.1");
        assert_eq!(p.port, port);
        assert_eq!(p.username, "tester");
        let items = p.prompts.clone();
        let _ = p.responder.send(Some(vec!["492817".to_string()]));
        items
    });
    let session = SshSession::connect_with(
        fx.password_config(),
        HashMap::new(),
        ev_tx,
        ConnectPrompts {
            host_key_tx: accept_all_host_keys(),
            auth_prompt_tx: Some(auth_tx),
        },
    )
    .await
    .unwrap()
    .session;
    assert_eq!(
        asked.await.unwrap(),
        vec![AuthPromptItem {
            prompt: "Verification code: ".into(),
            echo: true,
        }]
    );
    assert_eq!(
        fx.opts.ki_answers.lock().unwrap().as_slice(),
        [vec!["secret-pass".to_string(), "492817".to_string()]]
    );
    assert_eq!(session.exec("echo in").await.unwrap().trim(), "in");
    session.disconnect().await;

    // 3. A wrong code is an ordinary rejection; dismissing the prompt is a cancellation.
    let (ev_tx, _ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let (auth_tx, mut auth_rx) = mpsc::unbounded_channel::<AuthPrompt>();
    tokio::spawn(async move {
        while let Some(p) = auth_rx.recv().await {
            let _ = p.responder.send(Some(vec!["000000".to_string()]));
        }
    });
    let err = SshSession::connect_with(
        fx.password_config(),
        HashMap::new(),
        ev_tx,
        ConnectPrompts {
            host_key_tx: accept_all_host_keys(),
            auth_prompt_tx: Some(auth_tx),
        },
    )
    .await
    .err()
    .expect("wrong code must not log in");
    assert!(err.to_string().contains("rejected by the server"), "{err}");

    let (ev_tx, _ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let (auth_tx, mut auth_rx) = mpsc::unbounded_channel::<AuthPrompt>();
    tokio::spawn(async move {
        while let Some(p) = auth_rx.recv().await {
            let _ = p.responder.send(None);
        }
    });
    let err = SshSession::connect_with(
        fx.password_config(),
        HashMap::new(),
        ev_tx,
        ConnectPrompts {
            host_key_tx: accept_all_host_keys(),
            auth_prompt_tx: Some(auth_tx),
        },
    )
    .await
    .err()
    .expect("a dismissed prompt must not log in");
    assert_eq!(
        err.downcast_ref::<AuthChallengeError>(),
        Some(&AuthChallengeError::Cancelled)
    );
}

async fn port_is_free(port: u16) -> bool {
    for _ in 0..40 {
        if TcpListener::bind(("127.0.0.1", port)).await.is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn tunnel_ports_are_released_when_the_connection_drops() {
    let fx = Fixture::start(MockOptions::default()).await;

    // 1. The server goes away without the client calling disconnect().
    let (session, mut ev_rx) = fx.connect().await;
    let local = session
        .start_local_tunnel(0, "127.0.0.1".into(), 9, "tcp".into())
        .await
        .unwrap();
    let socks = session.start_dynamic_socks5_tunnel(0).await.unwrap();
    assert_eq!(session.list_tunnels().await.len(), 2);

    let _ = session
        .exec_with(
            "glyph-test drop-connection",
            ExecOptions::default().with_timeout(Some(Duration::from_secs(5))),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(5), session.wait_closed())
        .await
        .expect("wait_closed must resolve after an unexpected disconnect");
    assert!(!session.is_connected().await);

    let mut saw_disconnect_event = false;
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv()).await {
        if matches!(ev, SessionEvent::Disconnected(_)) {
            saw_disconnect_event = true;
            break;
        }
    }
    assert!(saw_disconnect_event);

    assert!(
        port_is_free(local.local_port).await,
        "-L listener must be gone"
    );
    assert!(
        port_is_free(socks.local_port).await,
        "-D listener must be gone"
    );
    assert!(session.list_tunnels().await.is_empty());

    // 2. The same tunnel can be created again on a new session, and is also released
    //    when that session is simply dropped.
    let (session2, _ev2) = fx.connect().await;
    let again = session2
        .start_local_tunnel(local.local_port, "127.0.0.1".into(), 9, "tcp".into())
        .await
        .expect("the port must be bindable again after a reconnect");
    assert_eq!(again.local_port, local.local_port);
    drop(session2);
    assert!(
        port_is_free(local.local_port).await,
        "dropping the session must stop its listeners"
    );
}

#[tokio::test]
async fn proxy_jump_connects_through_a_second_server() {
    let jump = Fixture::start(MockOptions::default()).await;
    let target = Fixture::start(MockOptions::default()).await;

    let (ev_tx, _ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let (hk_tx, mut hk_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();
    let prompted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let prompted_w = Arc::clone(&prompted);
    tokio::spawn(async move {
        while let Some(p) = hk_rx.recv().await {
            prompted_w
                .lock()
                .unwrap()
                .push((p.port, p.fingerprint_sha256.clone()));
            let _ = p.responder.send(true);
        }
    });

    let mut cfg = target.password_config();
    cfg.proxy_jump = Some(Box::new(jump.password_config()));
    let outcome = SshSession::connect(cfg, HashMap::new(), ev_tx, hk_tx)
        .await
        .unwrap();

    // Both hops had their host key checked, jump host first.
    assert_eq!(
        *prompted.lock().unwrap(),
        vec![
            (jump.addr.port(), jump.host_fp.clone()),
            (target.addr.port(), target.host_fp.clone()),
        ]
    );
    assert_eq!(outcome.newly_trusted_hosts.len(), 2);
    assert_eq!(
        outcome.session.exec("echo via_jump").await.unwrap().trim(),
        "via_jump"
    );
    outcome.session.disconnect().await;
}

// ── Password servers with a key attached ──────────────────────────────────────

/// Exports `input` (pointed at the mock server) from one vault, imports it into a second,
/// empty one, and returns the connection settings the second vault would use.
fn shared_to_another_vault(
    fx: &Fixture,
    with_leftover_vault_key: bool,
    private_key_path: &str,
) -> ConnectionConfig {
    let mut sender = VaultManager::open_for_test(fx.base_dir.join("sender"), [3u8; 32]).unwrap();
    let ssh_key_id = with_leftover_vault_key.then(|| {
        sender
            .generate_ssh_key("old", glyph_core::models::SshKeyAlgorithm::Ed25519, None)
            .unwrap()
            .id
    });
    sender
        .add_server(ServerConfigInput {
            name: "shared".into(),
            host: "127.0.0.1".into(),
            port: fx.addr.port(),
            username: "tester".into(),
            password: Some("secret-pass".into()),
            ssh_key_id,
            private_key_path: private_key_path.into(),
            ..Default::default()
        })
        .unwrap();
    let blob = sender.export_servers_encrypted("file-pass", None).unwrap();

    let mut receiver =
        VaultManager::open_for_test(fx.base_dir.join("receiver"), [4u8; 32]).unwrap();
    let list = receiver.decode_import_servers(&blob, "file-pass").unwrap();
    receiver.import_servers(list).unwrap();
    let id = receiver.list_servers()[0].id.clone();
    receiver.get_connection_config(&id).unwrap()
}

async fn assert_logs_in(cfg: ConnectionConfig) {
    let (ev_tx, _ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let session = SshSession::connect(cfg, HashMap::new(), ev_tx, accept_all_host_keys())
        .await
        .unwrap()
        .session;
    assert_eq!(session.exec("echo in").await.unwrap().trim(), "in");
    session.disconnect().await;
}

#[tokio::test]
async fn shared_password_server_with_a_leftover_vault_key_logs_in() {
    let fx = Fixture::start(MockOptions::default()).await;
    assert_logs_in(shared_to_another_vault(&fx, true, "")).await;
}

#[tokio::test]
async fn shared_password_server_with_a_missing_key_file_logs_in() {
    let fx = Fixture::start(MockOptions::default()).await;
    assert_logs_in(shared_to_another_vault(
        &fx,
        false,
        "/nonexistent-glyph-test/id_ed25519",
    ))
    .await;
}

#[tokio::test]
async fn unreadable_key_does_not_block_a_password_server() {
    let fx = Fixture::start(MockOptions::default()).await;
    let junk = fx.local.join("not-a-key");
    fs::write(&junk, "this is not a private key").unwrap();
    assert_logs_in(ConnectionConfig {
        private_key_path: Some(junk.display().to_string()),
        private_key_pem: Some("not a key either".into()),
        ..fx.password_config()
    })
    .await;
}

/// Servers saved as "Password (or Auto-Detect)" that really rely on the attached key.
#[tokio::test]
async fn password_server_that_relies_on_its_key_still_logs_in() {
    let mut fx = Fixture::start(MockOptions::default()).await;
    let key = PrivateKey::random(&mut UnwrapErr(SysRng), Algorithm::Ed25519).unwrap();
    let authorized = key.public_key().to_openssh().unwrap();
    let (addr, _, task) =
        spawn_mock_ssh_server(fx.sftp_root.clone(), Arc::new(Mutex::new(vec![authorized]))).await;
    std::mem::replace(&mut fx.server_task, task).abort();
    fx.addr = addr;
    let pem = key
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .unwrap()
        .to_string();
    let key_file = fx.local.join("id_test");
    fs::write(&key_file, &pem).unwrap();

    // No password saved; a saved password the server does not accept; a vault key.
    for (password, path, vault_pem) in [
        (None, Some(key_file.display().to_string()), None),
        (Some("outdated"), Some(key_file.display().to_string()), None),
        (None, None, Some(pem)),
    ] {
        assert_logs_in(ConnectionConfig {
            password: password.map(str::to_string),
            private_key_path: path,
            private_key_pem: vault_pem,
            ..fx.password_config()
        })
        .await;
    }
}

#[tokio::test]
async fn a_missing_key_is_an_error_for_a_key_server_and_explained_for_others() {
    let fx = Fixture::start(MockOptions::default()).await;
    for (method, password) in [
        (AuthMethod::KeyFile, Some("secret-pass")),
        (AuthMethod::Password, Some("wrong")),
    ] {
        let (ev_tx, _ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
        let err = SshSession::connect(
            ConnectionConfig {
                auth_method: method,
                password: password.map(str::to_string),
                private_key_path: Some("/nonexistent-glyph-test/id_ed25519".into()),
                ..fx.password_config()
            },
            HashMap::new(),
            ev_tx,
            accept_all_host_keys(),
        )
        .await
        .err()
        .expect("login cannot succeed")
        .to_string();
        assert!(err.contains("Could not read private key"), "{err}");
    }
}

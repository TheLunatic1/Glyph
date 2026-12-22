use crate::keysym::{KEYSYM_ALT_L, KEYSYM_CTRL_L, KEYSYM_DELETE};
use anyhow::{anyhow, bail, Context, Result};
use cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use des::Des;
use flate2::{Decompress, FlushDecompress, Status};
use iced::widget::image;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Notify};

const ENCODING_RAW: i32 = 0;
const ENCODING_COPYRECT: i32 = 1;
const ENCODING_HEXTILE: i32 = 5;
const ENCODING_ZLIB: i32 = 6;
const ENCODING_ZRLE: i32 = 16;
const ENCODING_DESKTOP_SIZE: i32 = -223;

/// Largest framebuffer side the client accepts from a server.
pub const MAX_FRAMEBUFFER_DIMENSION: u16 = 16_384;
/// Largest framebuffer area the client accepts (enough for 8K; 192 MiB of RGBA).
pub const MAX_FRAMEBUFFER_PIXELS: usize = 48 * 1024 * 1024;
/// Time allowed for the whole RFB handshake (version, security, ServerInit).
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
/// Server clipboard text beyond this size is read and thrown away.
const MAX_CUT_TEXT_BYTES: usize = 1024 * 1024;
const MAX_DESKTOP_NAME_BYTES: usize = 64 * 1024;

/// Largest strip of a frame, in bytes. The wgpu renderer uploads an image under 2 MiB
/// before drawing it, but a bigger one in the background, drawing nothing until it has
/// arrived: a whole screen in one image made the viewer flash blank at every update.
const MAX_STRIP_BYTES: usize = 1024 * 1024;

/// A band of full-width rows of the remote screen.
#[derive(Clone)]
pub struct FrameStrip {
    /// First row of the band.
    pub y: u16,
    pub width: u16,
    pub height: u16,
    /// Kept from frame to frame while the band does not change, so the renderer
    /// uploads only the bands that did.
    handle: image::Handle,
}

impl FrameStrip {
    /// Image handle for drawing this band. Cloning it does not copy the pixels.
    pub fn image_handle(&self) -> image::Handle {
        self.handle.clone()
    }

    fn pixels(&self) -> &[u8] {
        match &self.handle {
            image::Handle::Rgba { pixels, .. } => pixels,
            _ => &[],
        }
    }
}

/// Cuts `fb` into strips under [`MAX_STRIP_BYTES`], reusing the handle of every strip
/// of `previous` whose pixels are unchanged.
fn split_into_strips(
    fb: &[u8],
    width: u16,
    height: u16,
    previous: &[FrameStrip],
) -> Vec<FrameStrip> {
    let row_bytes = width as usize * 4;
    if row_bytes == 0 || height == 0 {
        return Vec::new();
    }
    let rows = (MAX_STRIP_BYTES / row_bytes).clamp(1, height as usize) as u16;
    let mut strips = Vec::with_capacity((height as usize).div_ceil(rows as usize));
    let mut y = 0u16;
    while y < height {
        let h = rows.min(height - y);
        let start = y as usize * row_bytes;
        let bytes = &fb[start..start + h as usize * row_bytes];
        let unchanged = previous
            .get(strips.len())
            .filter(|p| p.y == y && p.width == width && p.height == h && p.pixels() == bytes);
        let handle = match unchanged {
            Some(p) => p.handle.clone(),
            None => image::Handle::from_rgba(width as u32, h as u32, bytes.to_vec()),
        };
        strips.push(FrameStrip {
            y,
            width,
            height: h,
            handle,
        });
        y += h;
    }
    strips
}

/// A complete copy of the remote screen after one server update.
///
/// The client asks the server for the next update only after [`VncFrame::mark_presented`]
/// has been called, so frames cannot pile up faster than the UI shows them.
pub struct VncFrame {
    pub width: u16,
    pub height: u16,
    strips: Vec<FrameStrip>,
    presented: AtomicBool,
    gate: Arc<FrameGate>,
    cmd_tx: mpsc::UnboundedSender<VncCmd>,
}

impl VncFrame {
    /// RGBA pixels, `width * height * 4` bytes.
    pub fn rgba(&self) -> Vec<u8> {
        self.strips
            .iter()
            .flat_map(|s| s.pixels().iter().copied())
            .collect()
    }

    /// The screen as bands from top to bottom, for drawing.
    pub fn strips(&self) -> &[FrameStrip] {
        &self.strips
    }

    /// Tells the client that the UI has taken this frame. Call it once for every
    /// [`VncEvent::Frame`]; until then no further frame is produced.
    pub fn mark_presented(&self) {
        if self.presented.swap(true, Ordering::AcqRel) {
            return;
        }
        let flush_newer = {
            let mut state = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
            state.in_flight = false;
            state.dirty
        };
        if flush_newer {
            // The screen changed again while this frame was waiting; the reader emits the
            // newer state, and that frame's presentation requests the next update.
            self.gate.flush.notify_one();
        } else {
            let _ = self.cmd_tx.send(VncCmd::FramebufferUpdateRequest {
                incremental: true,
                x: 0,
                y: 0,
                w: self.width,
                h: self.height,
            });
        }
    }
}

impl std::fmt::Debug for VncFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VncFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

#[derive(Default)]
struct GateState {
    /// A frame was handed to the UI and has not been presented yet.
    in_flight: bool,
    /// The framebuffer changed while a frame was in flight.
    dirty: bool,
}

#[derive(Default)]
struct FrameGate {
    state: Mutex<GateState>,
    flush: Notify,
}

#[derive(Debug, Clone)]
pub enum VncEvent {
    Connected {
        desktop_name: String,
        width: u16,
        height: u16,
    },
    /// A new frame. The receiver must call [`VncFrame::mark_presented`] on it.
    Frame(Arc<VncFrame>),
    ServerClipboard(String),
    Disconnected(String),
    Error(String),
}

#[derive(Debug, Clone)]
enum VncCmd {
    KeyEvent {
        keysym: u32,
        down: bool,
    },
    PointerEvent {
        x: u16,
        y: u16,
        mask: u8,
    },
    ClientCutText(String),
    FramebufferUpdateRequest {
        incremental: bool,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
    },
    Disconnect,
}

#[derive(Clone)]
pub struct VncClientHandle {
    tx: mpsc::UnboundedSender<VncCmd>,
    dims: Arc<std::sync::Mutex<(u16, u16)>>,
}

impl std::fmt::Debug for VncClientHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VncClientHandle").finish()
    }
}

impl VncClientHandle {
    pub fn send_key(&self, keysym: u32, down: bool) {
        let _ = self.tx.send(VncCmd::KeyEvent { keysym, down });
    }

    pub fn send_pointer(&self, x: u16, y: u16, mask: u8) {
        let _ = self.tx.send(VncCmd::PointerEvent { x, y, mask });
    }

    /// Sends `steps` wheel clicks. In RFB a wheel click is a press and a release of a
    /// wheel button (`wheel_bit`: button 4 = `1 << 3` up, button 5 = `1 << 4` down), sent
    /// on top of the buttons currently held (`held_mask`).
    pub fn send_wheel(&self, x: u16, y: u16, held_mask: u8, wheel_bit: u8, steps: u8) {
        let held = held_mask & !wheel_bit;
        for _ in 0..steps {
            self.send_pointer(x, y, held | wheel_bit);
            self.send_pointer(x, y, held);
        }
    }

    pub fn send_ctrl_alt_del(&self) {
        for (ks, down) in [
            (KEYSYM_CTRL_L, true),
            (KEYSYM_ALT_L, true),
            (KEYSYM_DELETE, true),
            (KEYSYM_DELETE, false),
            (KEYSYM_ALT_L, false),
            (KEYSYM_CTRL_L, false),
        ] {
            self.send_key(ks, down);
        }
    }

    pub fn send_clipboard(&self, text: String) {
        let _ = self.tx.send(VncCmd::ClientCutText(text));
    }

    pub fn request_refresh(&self, incremental: bool) {
        let (w, h) = self.dims.lock().map(|g| *g).unwrap_or((1, 1));
        let _ = self.tx.send(VncCmd::FramebufferUpdateRequest {
            incremental,
            x: 0,
            y: 0,
            w,
            h,
        });
    }

    pub fn disconnect(&self) {
        let _ = self.tx.send(VncCmd::Disconnect);
    }
}

/// RFC 6143 §7.2.2 VNC Authentication challenge encryption (bit-reversed DES-ECB).
pub fn vnc_encrypt_challenge(password: &str, challenge: &[u8; 16]) -> [u8; 16] {
    vnc_encrypt_challenge_bytes(password.as_bytes(), challenge)
}

/// Same as [`vnc_encrypt_challenge`] for a password given as raw bytes. Only the first
/// eight bytes are used; a shorter password is padded with zero bytes.
pub fn vnc_encrypt_challenge_bytes(password: &[u8], challenge: &[u8; 16]) -> [u8; 16] {
    let mut key_bytes = [0u8; 8];
    for (i, b) in password.iter().take(8).enumerate() {
        key_bytes[i] = b.reverse_bits();
    }
    let cipher = Des::new_from_slice(&key_bytes).expect("8-byte DES key");
    let mut out = *challenge;
    cipher.encrypt_block((&mut out[0..8]).into());
    cipher.encrypt_block((&mut out[8..16]).into());
    out
}

/// The fixed key `vncpasswd` uses to hide the password in its file.
const PASSWD_FILE_KEY: [u8; 8] = [23, 82, 107, 6, 35, 78, 88, 7];

fn passwd_file_cipher() -> Des {
    let key = PASSWD_FILE_KEY.map(u8::reverse_bits);
    Des::new_from_slice(&key).expect("8-byte DES key")
}

/// The 8-byte password file `vncpasswd -f` writes, which VNC servers read with
/// `-rfbauth`. Only the first eight bytes of the password count.
pub fn vnc_password_file(password: &[u8]) -> [u8; 8] {
    let mut block = [0u8; 8];
    for (i, b) in password.iter().take(8).enumerate() {
        block[i] = *b;
    }
    passwd_file_cipher().encrypt_block((&mut block).into());
    block
}

/// The password in a [`vnc_password_file`], with trailing zero bytes removed.
pub fn vnc_password_from_file(file: &[u8; 8]) -> Vec<u8> {
    let mut block = *file;
    passwd_file_cipher().decrypt_block((&mut block).into());
    let len = block.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
    block[..len].to_vec()
}

/// Checks a framebuffer size announced by the server before anything is allocated for it.
fn validate_framebuffer_size(width: u16, height: u16) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("VNC server announced an empty {width}x{height} screen");
    }
    if width > MAX_FRAMEBUFFER_DIMENSION
        || height > MAX_FRAMEBUFFER_DIMENSION
        || (width as usize) * (height as usize) > MAX_FRAMEBUFFER_PIXELS
    {
        bail!("VNC server announced a {width}x{height} screen, larger than this client accepts");
    }
    Ok(())
}

/// RFB version to answer with. Only 3.3, 3.7 and 3.8 are published; anything else below
/// 3.7 is treated as 3.3 as RFC 6143 requires, and later versions are answered with 3.8.
fn negotiate_minor(major: u32, minor: u32) -> u8 {
    if major > 3 || (major == 3 && minor >= 8) {
        8
    } else if major == 3 && minor == 7 {
        7
    } else {
        3
    }
}

struct ServerInit {
    width: u16,
    height: u16,
    desktop_name: String,
}

async fn handshake<S>(stream: &mut S, password: Option<&str>) -> Result<ServerInit>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    // 1. ProtocolVersion handshake
    let mut ver_buf = [0u8; 12];
    stream
        .read_exact(&mut ver_buf)
        .await
        .context("Failed reading RFB server version")?;
    let ver_str = std::str::from_utf8(&ver_buf).unwrap_or("");
    if !ver_str.starts_with("RFB ") {
        return Err(anyhow!(
            "Remote endpoint did not send RFB banner: {ver_str:?}"
        ));
    }
    let major: u32 = ver_str.get(4..7).and_then(|s| s.parse().ok()).unwrap_or(3);
    let minor: u32 = ver_str.get(8..11).and_then(|s| s.parse().ok()).unwrap_or(8);

    let negotiated_minor = negotiate_minor(major, minor);
    let reply_ver = format!("RFB 003.{negotiated_minor:03}\n");
    stream.write_all(reply_ver.as_bytes()).await?;
    stream.flush().await?;

    // 2. Security handshake
    let chosen_sec = if negotiated_minor == 3 {
        let mut t = [0u8; 4];
        stream.read_exact(&mut t).await?;
        let sec = u32::from_be_bytes(t);
        if sec == 0 {
            let reason = read_rfb_string(stream).await.unwrap_or_default();
            return Err(anyhow!("VNC connection rejected: {reason}"));
        }
        u8::try_from(sec).map_err(|_| anyhow!("Unsupported VNC security type: {sec}"))?
    } else {
        let n_types = stream.read_u8().await?;
        if n_types == 0 {
            let reason = read_rfb_string(stream).await.unwrap_or_default();
            return Err(anyhow!("VNC handshake failed: {reason}"));
        }
        let mut types = vec![0u8; n_types as usize];
        stream.read_exact(&mut types).await?;

        let chosen = if password.is_some_and(|p| !p.is_empty()) {
            if types.contains(&2) {
                Some(2)
            } else if types.contains(&1) {
                Some(1)
            } else {
                None
            }
        } else if types.contains(&1) {
            Some(1)
        } else if types.contains(&2) {
            Some(2)
        } else {
            None
        }
        .ok_or_else(|| {
            anyhow!(
                "Server offers unsupported VNC security types: {types:?} (supports None/VNCAuth)"
            )
        })?;
        stream.write_u8(chosen).await?;
        stream.flush().await?;
        chosen
    };

    match chosen_sec {
        1 => {
            if negotiated_minor >= 8 {
                let res = stream.read_u32().await?;
                if res != 0 {
                    let reason = read_rfb_string(stream).await.unwrap_or_default();
                    return Err(anyhow!("VNC auth rejected: {reason}"));
                }
            }
        }
        2 => {
            let mut challenge = [0u8; 16];
            stream.read_exact(&mut challenge).await?;
            let pw = password.unwrap_or("");
            let response = vnc_encrypt_challenge(pw, &challenge);
            stream.write_all(&response).await?;
            stream.flush().await?;

            let res = stream.read_u32().await?;
            if res != 0 {
                let reason = if negotiated_minor >= 8 {
                    read_rfb_string(stream)
                        .await
                        .unwrap_or_else(|_| "Invalid VNC password".into())
                } else {
                    "Authentication failed".to_string()
                };
                return Err(anyhow!("VNC authentication failed: {reason}"));
            }
        }
        other => return Err(anyhow!("Unsupported VNC security type: {other}")),
    }

    // 3. ClientInit (shared = 1) + ServerInit
    stream.write_u8(1).await?;
    stream.flush().await?;

    let width = stream.read_u16().await?;
    let height = stream.read_u16().await?;
    validate_framebuffer_size(width, height)?;
    let mut _srv_pf = [0u8; 16];
    stream.read_exact(&mut _srv_pf).await?;
    let name_len = stream.read_u32().await? as usize;
    if name_len > MAX_DESKTOP_NAME_BYTES {
        bail!("VNC server sent a {name_len}-byte desktop name");
    }
    let mut name = vec![0u8; name_len];
    stream.read_exact(&mut name).await?;
    let desktop_name = String::from_utf8_lossy(&name).into_owned();

    // 4. SetPixelFormat: 32-bit little-endian RGBA8888 (R@0, G@8, B@16 -> direct RGBA vec)
    let mut set_pf = [0u8; 20];
    set_pf[0] = 0; // msg-type SetPixelFormat
    set_pf[4] = 32; // bits-per-pixel
    set_pf[5] = 24; // depth
    set_pf[6] = 0; // big-endian = false
    set_pf[7] = 1; // true-colour = true
    set_pf[8..10].copy_from_slice(&255u16.to_be_bytes()); // red-max
    set_pf[10..12].copy_from_slice(&255u16.to_be_bytes()); // green-max
    set_pf[12..14].copy_from_slice(&255u16.to_be_bytes()); // blue-max
    set_pf[14] = 0; // red-shift
    set_pf[15] = 8; // green-shift
    set_pf[16] = 16; // blue-shift
    stream.write_all(&set_pf).await?;

    // 5. SetEncodings, most preferred first. Zlib stays ahead of ZRLE so servers that
    // offered it before keep using it; servers without it (TigerVNC, RealVNC) pick ZRLE
    // or Hextile instead of falling back to Raw.
    let encodings = [
        ENCODING_ZLIB,
        ENCODING_ZRLE,
        ENCODING_HEXTILE,
        ENCODING_COPYRECT,
        ENCODING_RAW,
        ENCODING_DESKTOP_SIZE,
    ];
    let mut set_enc = Vec::with_capacity(4 + encodings.len() * 4);
    set_enc.push(2); // msg-type SetEncodings
    set_enc.push(0);
    set_enc.extend_from_slice(&(encodings.len() as u16).to_be_bytes());
    for enc in encodings {
        set_enc.extend_from_slice(&enc.to_be_bytes());
    }
    stream.write_all(&set_enc).await?;

    // 6. Initial full FramebufferUpdateRequest
    let mut req0 = [0u8; 10];
    req0[0] = 3;
    req0[1] = 0; // non-incremental
    req0[6..8].copy_from_slice(&width.to_be_bytes());
    req0[8..10].copy_from_slice(&height.to_be_bytes());
    stream.write_all(&req0).await?;
    stream.flush().await?;

    Ok(ServerInit {
        width,
        height,
        desktop_name,
    })
}

pub async fn connect_vnc_stream<S>(
    stream: S,
    password: Option<String>,
    event_tx: mpsc::UnboundedSender<VncEvent>,
) -> Result<VncClientHandle>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    connect_vnc_stream_with_timeout(stream, password, event_tx, HANDSHAKE_TIMEOUT).await
}

/// [`connect_vnc_stream`] with an explicit limit for the handshake. An endpoint that
/// accepts the connection but never completes the RFB handshake fails with an error
/// instead of leaving the caller waiting.
pub async fn connect_vnc_stream_with_timeout<S>(
    mut stream: S,
    password: Option<String>,
    event_tx: mpsc::UnboundedSender<VncEvent>,
    handshake_timeout: Duration,
) -> Result<VncClientHandle>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let init = tokio::time::timeout(
        handshake_timeout,
        handshake(&mut stream, password.as_deref()),
    )
    .await
    .map_err(|_| {
        anyhow!(
            "VNC server did not complete the handshake within {} s (is this a VNC port?)",
            handshake_timeout.as_secs_f32()
        )
    })??;
    let ServerInit {
        width,
        height,
        desktop_name,
    } = init;

    let dims = Arc::new(std::sync::Mutex::new((width, height)));
    let _ = event_tx.send(VncEvent::Connected {
        desktop_name,
        width,
        height,
    });

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<VncCmd>();
    let (rd, mut wr) = tokio::io::split(stream);

    // Writer task
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let res = match cmd {
                VncCmd::KeyEvent { keysym, down } => {
                    let mut buf = [0u8; 8];
                    buf[0] = 4;
                    buf[1] = u8::from(down);
                    buf[4..8].copy_from_slice(&keysym.to_be_bytes());
                    wr.write_all(&buf).await
                }
                VncCmd::PointerEvent { x, y, mask } => {
                    let mut buf = [0u8; 6];
                    buf[0] = 5;
                    buf[1] = mask;
                    buf[2..4].copy_from_slice(&x.to_be_bytes());
                    buf[4..6].copy_from_slice(&y.to_be_bytes());
                    wr.write_all(&buf).await
                }
                VncCmd::ClientCutText(text) => {
                    let bytes = text.as_bytes();
                    let mut buf = Vec::with_capacity(8 + bytes.len());
                    buf.push(6);
                    buf.extend_from_slice(&[0u8; 3]);
                    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
                    buf.extend_from_slice(bytes);
                    wr.write_all(&buf).await
                }
                VncCmd::FramebufferUpdateRequest {
                    incremental,
                    x,
                    y,
                    w,
                    h,
                } => {
                    let mut buf = [0u8; 10];
                    buf[0] = 3;
                    buf[1] = u8::from(incremental);
                    buf[2..4].copy_from_slice(&x.to_be_bytes());
                    buf[4..6].copy_from_slice(&y.to_be_bytes());
                    buf[6..8].copy_from_slice(&w.to_be_bytes());
                    buf[8..10].copy_from_slice(&h.to_be_bytes());
                    wr.write_all(&buf).await
                }
                VncCmd::Disconnect => {
                    let _ = wr.shutdown().await;
                    break;
                }
            };
            if res.is_err() {
                break;
            }
            let _ = wr.flush().await;
        }
    });

    // Dedicated Reader task (never aborted mid-packet!)
    let mut reader = FrameReader {
        rd: BufReader::with_capacity(64 * 1024, rd),
        fb: opaque_black_fb(width, height),
        strips: Vec::new(),
        width,
        height,
        zlib: Decompress::new(true),
        zrle: Decompress::new(true),
        dims: Arc::clone(&dims),
        gate: Arc::new(FrameGate::default()),
        cmd_tx: cmd_tx.clone(),
        event_tx,
    };
    tokio::spawn(async move {
        let reason = reader.run().await;
        let _ = reader.event_tx.send(VncEvent::Disconnected(reason));
        let _ = reader.cmd_tx.send(VncCmd::Disconnect);
    });

    Ok(VncClientHandle { tx: cmd_tx, dims })
}

struct FrameReader<R> {
    rd: R,
    fb: Vec<u8>,
    /// The strips of the last frame sent to the UI.
    strips: Vec<FrameStrip>,
    width: u16,
    height: u16,
    /// The Zlib encoding uses one deflate stream for the whole connection. It must never
    /// be reset, not even when the desktop is resized.
    zlib: Decompress,
    /// ZRLE has its own connection-long deflate stream.
    zrle: Decompress,
    dims: Arc<std::sync::Mutex<(u16, u16)>>,
    gate: Arc<FrameGate>,
    cmd_tx: mpsc::UnboundedSender<VncCmd>,
    event_tx: mpsc::UnboundedSender<VncEvent>,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    /// Reads server messages until the stream ends or the server breaks the protocol.
    /// Returns the reason to report.
    async fn run(&mut self) -> String {
        loop {
            let gate = Arc::clone(&self.gate);
            // `read_u8` is cancel safe, so waiting for either the next message or a
            // request to emit a held-back frame cannot lose protocol bytes.
            let next = tokio::select! {
                res = self.rd.read_u8() => res.ok(),
                _ = gate.flush.notified() => {
                    self.frame_changed(true);
                    continue;
                }
            };
            let Some(msg_type) = next else {
                return "VNC stream closed".into();
            };

            let res = match msg_type {
                0 => self.read_framebuffer_update().await,
                1 => self.skip_colour_map().await,
                2 => Ok(()), // Bell (no payload)
                3 => self.read_server_cut_text().await,
                other => Err(anyhow!("Unknown RFB server message type: {other}")),
            };
            if let Err(e) = res {
                let io_closed = e
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::UnexpectedEof);
                if io_closed {
                    return "VNC stream closed in the middle of a message".into();
                }
                let message = e.to_string();
                let _ = self.event_tx.send(VncEvent::Error(message.clone()));
                return message;
            }
        }
    }

    async fn read_framebuffer_update(&mut self) -> Result<()> {
        self.rd.read_u8().await?; // padding
        let n_rects = self.rd.read_u16().await?;

        for _ in 0..n_rects {
            let rx = self.rd.read_u16().await?;
            let ry = self.rd.read_u16().await?;
            let rw = self.rd.read_u16().await?;
            let rh = self.rd.read_u16().await?;
            let enc = self.rd.read_i32().await?;

            if enc == ENCODING_DESKTOP_SIZE {
                validate_framebuffer_size(rw, rh)?;
                self.width = rw;
                self.height = rh;
                self.fb = opaque_black_fb(rw, rh);
                if let Ok(mut g) = self.dims.lock() {
                    *g = (rw, rh);
                }
                continue;
            }

            if rw == 0 || rh == 0 {
                continue;
            }
            // Every size below is derived from the rectangle, so it must lie inside the
            // framebuffer before anything is allocated or read for it.
            self.check_rect(rx, ry, rw, rh, "rectangle")?;
            let pixel_bytes = (rw as usize) * (rh as usize) * 4;

            match enc {
                ENCODING_RAW => {
                    let mut raw = vec![0u8; pixel_bytes];
                    self.rd.read_exact(&mut raw).await?;
                    blit_rect(&mut self.fb, self.width, self.height, rx, ry, rw, rh, &raw);
                }
                ENCODING_COPYRECT => {
                    let sx = self.rd.read_u16().await?;
                    let sy = self.rd.read_u16().await?;
                    self.check_rect(sx, sy, rw, rh, "CopyRect source")?;
                    copy_rect(
                        &mut self.fb,
                        self.width,
                        self.height,
                        sx,
                        sy,
                        rx,
                        ry,
                        rw,
                        rh,
                    );
                }
                ENCODING_ZLIB => {
                    let compressed = self.read_compressed(pixel_bytes).await?;
                    let raw = inflate_rect(&mut self.zlib, &compressed, pixel_bytes)
                        .map_err(|e| anyhow!("Zlib decode failed: {e}"))?;
                    blit_rect(&mut self.fb, self.width, self.height, rx, ry, rw, rh, &raw);
                }
                ENCODING_HEXTILE => {
                    let raw = read_hextile_rect(&mut self.rd, rw, rh).await?;
                    blit_rect(&mut self.fb, self.width, self.height, rx, ry, rw, rh, &raw);
                }
                ENCODING_ZRLE => {
                    let compressed = self.read_compressed(pixel_bytes).await?;
                    // Worst case is raw tiles: 3 bytes per pixel plus one byte per tile.
                    let max_len = pixel_bytes + (rw as usize / 64 + 1) * (rh as usize / 64 + 1);
                    let data = inflate_all(&mut self.zrle, &compressed, max_len)
                        .map_err(|e| anyhow!("ZRLE decode failed: {e}"))?;
                    let raw = decode_zrle(&data, rw, rh)
                        .map_err(|e| anyhow!("ZRLE decode failed: {e}"))?;
                    blit_rect(&mut self.fb, self.width, self.height, rx, ry, rw, rh, &raw);
                }
                other => bail!("Unsupported VNC rectangle encoding: {other}"),
            }
        }

        self.frame_changed(false);
        Ok(())
    }

    fn check_rect(&self, x: u16, y: u16, w: u16, h: u16, what: &str) -> Result<()> {
        let fits = (x as u32) + (w as u32) <= self.width as u32
            && (y as u32) + (h as u32) <= self.height as u32;
        if !fits {
            bail!(
                "VNC server sent a {what} {w}x{h} at ({x},{y}) outside the {}x{} screen",
                self.width,
                self.height
            );
        }
        Ok(())
    }

    /// Reads a length-prefixed deflate block for a rectangle of `pixel_bytes` raw bytes.
    /// Deflate never grows data by more than a fraction of a percent plus a few bytes per
    /// block, so a length far above the raw size can only be a broken or hostile server.
    async fn read_compressed(&mut self, pixel_bytes: usize) -> Result<Vec<u8>> {
        let len = self.rd.read_u32().await? as usize;
        let limit = pixel_bytes + pixel_bytes / 2 + 4096;
        if len > limit {
            bail!("VNC server sent {len} compressed bytes for a rectangle of {pixel_bytes} bytes");
        }
        let mut compressed = vec![0u8; len];
        self.rd.read_exact(&mut compressed).await?;
        Ok(compressed)
    }

    /// Hands the current framebuffer to the UI, unless the previous frame has not been
    /// presented yet; in that case the change is remembered and emitted afterwards.
    /// `flush_only` emits only if such a change is pending.
    fn frame_changed(&mut self, flush_only: bool) {
        {
            let mut state = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.in_flight {
                if !flush_only {
                    state.dirty = true;
                }
                return;
            }
            if flush_only && !state.dirty {
                return;
            }
            state.in_flight = true;
            state.dirty = false;
        }
        self.strips = split_into_strips(&self.fb, self.width, self.height, &self.strips);
        let _ = self.event_tx.send(VncEvent::Frame(Arc::new(VncFrame {
            width: self.width,
            height: self.height,
            strips: self.strips.clone(),
            presented: AtomicBool::new(false),
            gate: Arc::clone(&self.gate),
            cmd_tx: self.cmd_tx.clone(),
        })));
    }

    async fn skip_colour_map(&mut self) -> Result<()> {
        // SetColourMapEntries: not used with a true-colour pixel format.
        self.rd.read_u8().await?;
        self.rd.read_u16().await?;
        let n_colors = self.rd.read_u16().await?;
        discard(&mut self.rd, (n_colors as usize) * 6).await
    }

    async fn read_server_cut_text(&mut self) -> Result<()> {
        let mut pad = [0u8; 3];
        self.rd.read_exact(&mut pad).await?;
        let len = self.rd.read_u32().await? as usize;
        let kept = len.min(MAX_CUT_TEXT_BYTES);
        let mut text_bytes = vec![0u8; kept];
        self.rd.read_exact(&mut text_bytes).await?;
        discard(&mut self.rd, len - kept).await?;
        let txt = String::from_utf8_lossy(&text_bytes).into_owned();
        let _ = self.event_tx.send(VncEvent::ServerClipboard(txt));
        Ok(())
    }
}

/// Reads and drops `len` bytes without allocating for them.
async fn discard<R: AsyncRead + Unpin>(rd: &mut R, mut len: usize) -> Result<()> {
    let mut scratch = [0u8; 8192];
    while len > 0 {
        let n = len.min(scratch.len());
        rd.read_exact(&mut scratch[..n]).await?;
        len -= n;
    }
    Ok(())
}

fn opaque_black_fb(w: u16, h: u16) -> Vec<u8> {
    [0u8, 0, 0, 255].repeat((w as usize) * (h as usize))
}

async fn read_rfb_string<R: tokio::io::AsyncRead + Unpin>(rd: &mut R) -> Result<String> {
    let len = rd.read_u32().await? as usize;
    let clamped = len.min(64 * 1024);
    let mut buf = vec![0u8; clamped];
    rd.read_exact(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn inflate_rect(dec: &mut Decompress, compressed: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut out = vec![0u8; expected_len];
    let mut in_offset = 0;
    let mut out_offset = 0;
    while out_offset < expected_len {
        let before_in = dec.total_in();
        let before_out = dec.total_out();
        let status = dec.decompress(
            &compressed[in_offset..],
            &mut out[out_offset..],
            FlushDecompress::Sync,
        )?;
        let consumed = (dec.total_in() - before_in) as usize;
        let produced = (dec.total_out() - before_out) as usize;
        in_offset += consumed;
        out_offset += produced;
        if out_offset >= expected_len {
            break;
        }
        if matches!(status, Status::StreamEnd) || (consumed == 0 && produced == 0) {
            return Err(anyhow!(
                "Incomplete Zlib rect: got {out_offset}/{expected_len} bytes"
            ));
        }
    }
    Ok(out)
}

/// Inflates everything in `compressed` (one sync-flushed block of a longer stream) and
/// refuses to produce more than `max_len` bytes.
fn inflate_all(dec: &mut Decompress, compressed: &[u8], max_len: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut in_offset = 0;
    loop {
        let before_in = dec.total_in();
        let before_out = dec.total_out();
        let status = dec.decompress(&compressed[in_offset..], &mut chunk, FlushDecompress::Sync)?;
        let consumed = (dec.total_in() - before_in) as usize;
        let produced = (dec.total_out() - before_out) as usize;
        in_offset += consumed;
        if out.len() + produced > max_len {
            bail!("decompressed data exceeds the {max_len} bytes the rectangle can hold");
        }
        out.extend_from_slice(&chunk[..produced]);
        let input_done = in_offset >= compressed.len();
        if matches!(status, Status::StreamEnd)
            || (input_done && produced < chunk.len())
            || (consumed == 0 && produced == 0)
        {
            return Ok(out);
        }
    }
}

/// Hextile (RFC 6143 §7.7.4): 16x16 tiles, each raw or a background plus coloured
/// sub-rectangles. Returns the rectangle as RGBA rows.
async fn read_hextile_rect<R: AsyncRead + Unpin>(rd: &mut R, rw: u16, rh: u16) -> Result<Vec<u8>> {
    const RAW: u8 = 1;
    const BACKGROUND_SPECIFIED: u8 = 2;
    const FOREGROUND_SPECIFIED: u8 = 4;
    const ANY_SUBRECTS: u8 = 8;
    const SUBRECTS_COLOURED: u8 = 16;

    let (rw, rh) = (rw as usize, rh as usize);
    let mut out = vec![0u8; rw * rh * 4];
    let mut background = [0u8; 4];
    let mut foreground = [0u8; 4];
    let mut tile_raw = [0u8; 16 * 16 * 4];

    for ty in (0..rh).step_by(16) {
        let th = (rh - ty).min(16);
        for tx in (0..rw).step_by(16) {
            let tw = (rw - tx).min(16);
            let sub = rd.read_u8().await?;
            if sub & RAW != 0 {
                let raw = &mut tile_raw[..tw * th * 4];
                rd.read_exact(raw).await?;
                for row in 0..th {
                    let dst = ((ty + row) * rw + tx) * 4;
                    out[dst..dst + tw * 4].copy_from_slice(&raw[row * tw * 4..(row + 1) * tw * 4]);
                }
                continue;
            }
            if sub & BACKGROUND_SPECIFIED != 0 {
                rd.read_exact(&mut background).await?;
            }
            if sub & FOREGROUND_SPECIFIED != 0 {
                rd.read_exact(&mut foreground).await?;
            }
            fill_block(&mut out, rw, tx, ty, tw, th, background);
            if sub & ANY_SUBRECTS != 0 {
                let count = rd.read_u8().await?;
                for _ in 0..count {
                    let mut colour = foreground;
                    if sub & SUBRECTS_COLOURED != 0 {
                        rd.read_exact(&mut colour).await?;
                    }
                    let xy = rd.read_u8().await?;
                    let wh = rd.read_u8().await?;
                    let sx = (xy >> 4) as usize;
                    let sy = (xy & 0x0F) as usize;
                    let sw = (wh >> 4) as usize + 1;
                    let sh = (wh & 0x0F) as usize + 1;
                    if sx + sw > tw || sy + sh > th {
                        bail!("Hextile sub-rectangle lies outside its tile");
                    }
                    fill_block(&mut out, rw, tx + sx, ty + sy, sw, sh, colour);
                }
            }
        }
    }
    Ok(out)
}

/// Fills a `w` x `h` block at (`x`, `y`) of an RGBA buffer that is `stride` pixels wide.
fn fill_block(buf: &mut [u8], stride: usize, x: usize, y: usize, w: usize, h: usize, px: [u8; 4]) {
    for row in y..y + h {
        let start = (row * stride + x) * 4;
        // The slice length is a multiple of four, so every chunk is one whole pixel.
        for pixel in buf[start..start + w * 4].chunks_mut(4) {
            pixel.copy_from_slice(&px);
        }
    }
}

/// Cursor over the inflated bytes of a ZRLE rectangle.
struct ZrleInput<'a> {
    data: &'a [u8],
    pos: usize,
}

impl ZrleInput<'_> {
    fn byte(&mut self) -> Result<u8> {
        let b = *self
            .data
            .get(self.pos)
            .ok_or_else(|| anyhow!("data ends in the middle of a tile"))?;
        self.pos += 1;
        Ok(b)
    }

    /// A CPIXEL: with the 32-bit little-endian true-colour format this client requests,
    /// the three colour bytes in R, G, B order.
    fn cpixel(&mut self) -> Result<[u8; 4]> {
        let bytes = self
            .data
            .get(self.pos..self.pos + 3)
            .ok_or_else(|| anyhow!("data ends in the middle of a pixel"))?;
        self.pos += 3;
        Ok([bytes[0], bytes[1], bytes[2], 255])
    }

    fn palette(&mut self, size: usize) -> Result<Vec<[u8; 4]>> {
        (0..size).map(|_| self.cpixel()).collect()
    }

    /// Run length: 1 plus the sum of bytes up to and including the first one below 255.
    fn run_length(&mut self) -> Result<usize> {
        let mut len = 1usize;
        loop {
            let b = self.byte()?;
            len += b as usize;
            if b != 255 {
                return Ok(len);
            }
        }
    }
}

/// ZRLE (RFC 6143 §7.7.6): 64x64 tiles, each raw, solid, palette-packed or run-length
/// encoded. `data` is the inflated payload. Returns the rectangle as RGBA rows.
fn decode_zrle(data: &[u8], rw: u16, rh: u16) -> Result<Vec<u8>> {
    let (rw, rh) = (rw as usize, rh as usize);
    let mut out = vec![0u8; rw * rh * 4];
    let mut input = ZrleInput { data, pos: 0 };
    let mut tile: Vec<[u8; 4]> = Vec::with_capacity(64 * 64);

    for ty in (0..rh).step_by(64) {
        let th = (rh - ty).min(64);
        for tx in (0..rw).step_by(64) {
            let tw = (rw - tx).min(64);
            let pixels = tw * th;
            tile.clear();

            let sub = input.byte()?;
            match sub {
                0 => {
                    for _ in 0..pixels {
                        tile.push(input.cpixel()?);
                    }
                }
                1 => {
                    let px = input.cpixel()?;
                    tile.resize(pixels, px);
                }
                2..=16 => {
                    let palette = input.palette(sub as usize)?;
                    let bits = match sub {
                        2 => 1,
                        3..=4 => 2,
                        _ => 4,
                    };
                    // Each row starts on a byte boundary; indexes are packed MSB first.
                    for _ in 0..th {
                        let mut current = 0u8;
                        let mut left = 0u32;
                        for _ in 0..tw {
                            if left == 0 {
                                current = input.byte()?;
                                left = 8;
                            }
                            left -= bits;
                            let index = ((current >> left) & ((1 << bits) - 1)) as usize;
                            let px = palette
                                .get(index)
                                .ok_or_else(|| anyhow!("palette index out of range"))?;
                            tile.push(*px);
                        }
                    }
                }
                128 => {
                    while tile.len() < pixels {
                        let px = input.cpixel()?;
                        let run = input.run_length()?;
                        if tile.len() + run > pixels {
                            bail!("run is longer than its tile");
                        }
                        tile.resize(tile.len() + run, px);
                    }
                }
                130..=255 => {
                    let palette = input.palette(sub as usize - 128)?;
                    while tile.len() < pixels {
                        let code = input.byte()?;
                        let px = *palette
                            .get((code & 0x7F) as usize)
                            .ok_or_else(|| anyhow!("palette index out of range"))?;
                        let run = if code & 0x80 != 0 {
                            input.run_length()?
                        } else {
                            1
                        };
                        if tile.len() + run > pixels {
                            bail!("run is longer than its tile");
                        }
                        tile.resize(tile.len() + run, px);
                    }
                }
                other => bail!("unknown tile type {other}"),
            }

            for row in 0..th {
                let dst = ((ty + row) * rw + tx) * 4;
                for (pixel, px) in out[dst..dst + tw * 4]
                    .chunks_mut(4)
                    .zip(&tile[row * tw..(row + 1) * tw])
                {
                    pixel.copy_from_slice(px);
                }
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn blit_rect(fb: &mut [u8], fb_w: u16, fb_h: u16, rx: u16, ry: u16, rw: u16, rh: u16, src: &[u8]) {
    let fw = fb_w as usize;
    let fh = fb_h as usize;
    for row in 0..(rh as usize) {
        let dst_y = ry as usize + row;
        if dst_y >= fh {
            break;
        }
        let src_row_off = row * (rw as usize) * 4;
        for col in 0..(rw as usize) {
            let dst_x = rx as usize + col;
            if dst_x >= fw {
                break;
            }
            let s_idx = src_row_off + col * 4;
            let d_idx = (dst_y * fw + dst_x) * 4;
            if s_idx + 3 < src.len() && d_idx + 3 < fb.len() {
                fb[d_idx] = src[s_idx];
                fb[d_idx + 1] = src[s_idx + 1];
                fb[d_idx + 2] = src[s_idx + 2];
                fb[d_idx + 3] = 255;
            }
        }
    }
}

/// Copies a rectangle within the framebuffer. The caller has checked that both the source
/// and the destination lie inside it, which bounds the temporary copy.
#[allow(clippy::too_many_arguments)]
fn copy_rect(
    fb: &mut [u8],
    fb_w: u16,
    fb_h: u16,
    sx: u16,
    sy: u16,
    rx: u16,
    ry: u16,
    rw: u16,
    rh: u16,
) {
    let fw = fb_w as usize;
    let fh = fb_h as usize;
    let mut temp = vec![0u8; (rw as usize) * (rh as usize) * 4];
    for row in 0..(rh as usize) {
        let src_y = sy as usize + row;
        if src_y >= fh {
            continue;
        }
        for col in 0..(rw as usize) {
            let src_x = sx as usize + col;
            if src_x >= fw {
                continue;
            }
            let s_idx = (src_y * fw + src_x) * 4;
            let t_idx = (row * (rw as usize) + col) * 4;
            temp[t_idx..t_idx + 4].copy_from_slice(&fb[s_idx..s_idx + 4]);
        }
    }
    blit_rect(fb, fb_w, fb_h, rx, ry, rw, rh, &temp);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_cut_into_small_strips_and_unchanged_ones_are_reused() {
        let (w, h) = (1366u16, 768u16);
        let mut fb = opaque_black_fb(w, h);
        let first = split_into_strips(&fb, w, h, &[]);
        assert!(first.len() > 1);
        assert_eq!(first[0].y, 0);
        let mut next_y = 0;
        for s in &first {
            assert_eq!(s.y, next_y);
            assert_eq!(s.width, w);
            // Small enough for the renderer to upload before drawing.
            assert!(s.pixels().len() <= MAX_STRIP_BYTES);
            next_y += s.height;
        }
        assert_eq!(next_y, h);
        let whole: Vec<u8> = first.iter().flat_map(|s| s.pixels().to_vec()).collect();
        assert_eq!(whole, fb);

        // A change in the last row gives that strip a new image; the others keep theirs.
        let last = fb.len() - 4;
        fb[last] = 200;
        let second = split_into_strips(&fb, w, h, &first);
        let n = second.len();
        for i in 0..n - 1 {
            assert_eq!(second[i].handle.id(), first[i].handle.id());
        }
        assert_ne!(second[n - 1].handle.id(), first[n - 1].handle.id());
        assert_eq!(
            second[n - 1].pixels()[second[n - 1].pixels().len() - 4],
            200
        );

        // A resized desktop reuses nothing.
        let small = opaque_black_fb(8, 8);
        let resized = split_into_strips(&small, 8, 8, &second);
        assert_eq!(resized.len(), 1);
        assert_ne!(resized[0].handle.id(), second[0].handle.id());
        assert!(split_into_strips(&[], 0, 0, &[]).is_empty());
    }

    fn hex16(s: &str) -> [u8; 16] {
        let mut out = [0u8; 16];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
        }
        out
    }

    #[test]
    fn vnc_des_challenge_response_matches_known_answer_vectors() {
        // The DES sample from FIPS PUB 81 (key 0123456789abcdef, plaintext "Now is the
        // time for all "). VNC uses each password byte bit-reversed as the DES key, so the
        // password whose reversed bytes give that key must produce the published ciphertext.
        let fips_key = [0x01u8, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef];
        let password: Vec<u8> = fips_key.iter().map(|b| b.reverse_bits()).collect();
        assert_eq!(
            vnc_encrypt_challenge_bytes(&password, b"Now is the time "),
            hex16("3fa40e8a984d48156a271787ab8883f9")
        );

        // Responses for ASCII passwords, computed independently with OpenSSL's DES-ECB
        // and a bit-reversed key.
        let challenge = hex16("00112233445566778899aabbccddeeff");
        assert_eq!(
            vnc_encrypt_challenge("vncpass", &challenge),
            hex16("d26fa0a043e5980635c6277376ae7ffe")
        );
        assert_eq!(
            vnc_encrypt_challenge("password", &challenge),
            hex16("b7b9c87777661a7a2299733209bfdfce")
        );
        assert_eq!(
            vnc_encrypt_challenge("", &challenge),
            hex16("74f4ae777aa431e89ca4757b2414f4d7")
        );
    }

    #[test]
    fn vnc_password_files_match_vncpasswd() {
        // `printf password | vncpasswd -f | xxd -p`
        let file = vnc_password_file(b"password");
        assert_eq!(file, hex8("dbd83cfd727a1458"));
        assert_eq!(vnc_password_from_file(&file), b"password");
        assert_eq!(vnc_password_from_file(&vnc_password_file(b"ab")), b"ab");
        assert_eq!(vnc_password_file(b"password-and-more"), file);
    }

    fn hex8(s: &str) -> [u8; 8] {
        let mut out = [0u8; 8];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
        }
        out
    }

    #[test]
    fn vnc_password_is_limited_to_eight_characters() {
        let challenge = hex16("00112233445566778899aabbccddeeff");
        // The ninth character is ignored...
        assert_eq!(
            vnc_encrypt_challenge("password1", &challenge),
            vnc_encrypt_challenge("password", &challenge)
        );
        // ...the eighth is not.
        assert_ne!(
            vnc_encrypt_challenge("passwor", &challenge),
            vnc_encrypt_challenge("password", &challenge)
        );
    }

    #[test]
    fn unknown_protocol_versions_are_mapped_as_the_rfc_requires() {
        assert_eq!(negotiate_minor(3, 3), 3);
        assert_eq!(negotiate_minor(3, 5), 3);
        assert_eq!(negotiate_minor(3, 6), 3);
        assert_eq!(negotiate_minor(3, 7), 7);
        assert_eq!(negotiate_minor(3, 8), 8);
        assert_eq!(negotiate_minor(3, 889), 8);
        assert_eq!(negotiate_minor(4, 1), 8);
    }

    #[test]
    fn framebuffer_size_limits() {
        assert!(validate_framebuffer_size(1920, 1080).is_ok());
        assert!(validate_framebuffer_size(7680, 4320).is_ok());
        assert!(validate_framebuffer_size(0, 10).is_err());
        assert!(validate_framebuffer_size(65535, 65535).is_err());
        assert!(validate_framebuffer_size(16384, 16384).is_err());
        assert!(validate_framebuffer_size(MAX_FRAMEBUFFER_DIMENSION + 1, 1).is_err());
    }

    #[test]
    fn zrle_tile_types_decode() {
        // 4x2 rectangle, one tile per case.
        let red = [255, 0, 0];
        let green = [0, 255, 0];
        let blue = [0, 0, 255];
        let px = |c: [u8; 3]| [c[0], c[1], c[2], 255];

        // Raw.
        let mut data = vec![0u8];
        for c in [red, green, blue, red, green, blue, red, green] {
            data.extend_from_slice(&c);
        }
        let out = decode_zrle(&data, 4, 2).unwrap();
        assert_eq!(out[0..4], px(red));
        assert_eq!(out[4..8], px(green));
        assert_eq!(out[28..32], px(green));

        // Solid.
        let mut data = vec![1u8];
        data.extend_from_slice(&blue);
        let out = decode_zrle(&data, 4, 2).unwrap();
        assert!(out.chunks(4).all(|p| p == px(blue)));

        // Packed palette of 2 (1 bit per pixel, rows padded to a byte).
        let mut data = vec![2u8];
        data.extend_from_slice(&red);
        data.extend_from_slice(&green);
        data.push(0b0101_0000); // row 0: r g r g
        data.push(0b1100_0000); // row 1: g g r r
        let out = decode_zrle(&data, 4, 2).unwrap();
        let colours: Vec<[u8; 4]> = out.chunks(4).map(|p| [p[0], p[1], p[2], p[3]]).collect();
        assert_eq!(
            colours,
            vec![
                px(red),
                px(green),
                px(red),
                px(green),
                px(green),
                px(green),
                px(red),
                px(red)
            ]
        );

        // Packed palette of 3 (2 bits per pixel).
        let mut data = vec![3u8];
        for c in [red, green, blue] {
            data.extend_from_slice(&c);
        }
        data.push(0b00_01_10_00); // r g b r
        data.push(0b10_10_01_00); // b b g r
        let out = decode_zrle(&data, 4, 2).unwrap();
        assert_eq!(out[8..12], px(blue));
        assert_eq!(out[16..20], px(blue));
        assert_eq!(out[24..28], px(green));

        // Plain RLE: 3 red, then 5 blue.
        let mut data = vec![128u8];
        data.extend_from_slice(&red);
        data.push(2);
        data.extend_from_slice(&blue);
        data.push(4);
        let out = decode_zrle(&data, 4, 2).unwrap();
        assert_eq!(out[8..12], px(red));
        assert_eq!(out[12..16], px(blue));

        // Palette RLE: palette of 2; index 1 single, index 0 run of 6, index 1 single.
        let mut data = vec![130u8];
        data.extend_from_slice(&red);
        data.extend_from_slice(&green);
        data.extend_from_slice(&[1, 0x80, 5, 1]);
        let out = decode_zrle(&data, 4, 2).unwrap();
        assert_eq!(out[0..4], px(green));
        assert_eq!(out[4..8], px(red));
        assert_eq!(out[24..28], px(red));
        assert_eq!(out[28..32], px(green));
    }

    #[test]
    fn zrle_long_runs_and_multiple_tiles() {
        // 70x65: four tiles (64x64, 6x64, 64x1, 6x1), each solid via a long RLE run.
        let mut data = Vec::new();
        for (pixels, colour) in [(4096usize, 10u8), (384, 20), (64, 30), (6, 40)] {
            data.push(128);
            data.extend_from_slice(&[colour, colour, colour]);
            let mut rest = pixels - 1;
            while rest >= 255 {
                data.push(255);
                rest -= 255;
            }
            data.push(rest as u8);
        }
        let out = decode_zrle(&data, 70, 65).unwrap();
        let at = |x: usize, y: usize| out[(y * 70 + x) * 4];
        assert_eq!(at(0, 0), 10);
        assert_eq!(at(63, 63), 10);
        assert_eq!(at(64, 0), 20);
        assert_eq!(at(69, 63), 20);
        assert_eq!(at(0, 64), 30);
        assert_eq!(at(69, 64), 40);
    }

    #[test]
    fn zrle_rejects_malformed_tiles() {
        // Truncated raw tile.
        assert!(decode_zrle(&[0, 1, 2, 3], 4, 2).is_err());
        // Run longer than the tile.
        assert!(decode_zrle(&[128, 1, 2, 3, 200], 4, 2).is_err());
        // Palette index out of range.
        assert!(decode_zrle(&[130, 1, 1, 1, 2, 2, 2, 5], 4, 2).is_err());
        // Unused tile type.
        assert!(decode_zrle(&[17], 4, 2).is_err());
        // Never-terminated run length.
        assert!(decode_zrle(&[128, 1, 2, 3, 255, 255], 4, 2).is_err());
    }

    #[tokio::test]
    async fn hextile_tiles_decode() {
        // 20x4 rectangle: a 16x4 tile and a 4x4 tile.
        let mut wire = Vec::new();
        // Tile 1: background red, one foreground-coloured subrect 2x2 at (1,1) in green.
        wire.push(2 | 4 | 8);
        wire.extend_from_slice(&[255, 0, 0, 0]);
        wire.extend_from_slice(&[0, 255, 0, 0]);
        wire.push(1);
        wire.push(0x11);
        wire.push(0x11);
        // Tile 2: keeps the background, one coloured subrect 1x1 at (3,3) in blue.
        wire.push(8 | 16);
        wire.push(1);
        wire.extend_from_slice(&[0, 0, 255, 0]);
        wire.push(0x33);
        wire.push(0x00);
        let mut rd = &wire[..];
        let out = read_hextile_rect(&mut rd, 20, 4).await.unwrap();
        let at = |x: usize, y: usize| {
            let i = (y * 20 + x) * 4;
            [out[i], out[i + 1], out[i + 2]]
        };
        assert_eq!(at(0, 0), [255, 0, 0]);
        assert_eq!(at(1, 1), [0, 255, 0]);
        assert_eq!(at(2, 2), [0, 255, 0]);
        assert_eq!(at(3, 3), [255, 0, 0]);
        assert_eq!(at(16, 0), [255, 0, 0]);
        assert_eq!(at(19, 3), [0, 0, 255]);
        assert!(rd.is_empty());

        // Raw tile.
        let mut wire = vec![1u8];
        for i in 0..4u8 {
            wire.extend_from_slice(&[i, i, i, 0]);
        }
        let mut rd = &wire[..];
        let out = read_hextile_rect(&mut rd, 2, 2).await.unwrap();
        assert_eq!(out[12], 3);

        // A subrect that leaves its tile is refused.
        let wire = [8u8, 1, 0x30, 0x10];
        let mut rd = &wire[..];
        assert!(read_hextile_rect(&mut rd, 4, 4).await.is_err());
    }

    #[test]
    fn inflate_all_refuses_oversized_output() {
        use flate2::{Compress, Compression, FlushCompress};
        let raw = vec![7u8; 100_000];
        let mut comp = Compress::new(Compression::default(), true);
        let mut packed = vec![0u8; 4096];
        comp.compress(&raw, &mut packed, FlushCompress::Sync)
            .unwrap();
        packed.truncate(comp.total_out() as usize);

        let mut dec = Decompress::new(true);
        assert_eq!(inflate_all(&mut dec, &packed, 100_000).unwrap(), raw);
        let mut dec = Decompress::new(true);
        assert!(inflate_all(&mut dec, &packed, 50_000).is_err());
    }
}

use crate::crypto::write_restricted_file;
use crate::models::{KnockProtocol, PortKnockStep};
use crate::ssh::SessionEvent;
use anyhow::{anyhow, Context, Result};
use directories::{BaseDirs, ProjectDirs};
use libloading::Library;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::ffi::{c_char, c_int, c_short, c_uint, c_void, CStr, CString};
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::{mpsc, Mutex};

#[cfg(target_os = "windows")]
type ZtsSsize = c_int;
#[cfg(not(target_os = "windows"))]
type ZtsSsize = isize;

const ZTS_ERR_OK: c_int = 0;

const ZTS_AF_INET: c_int = 0x0002;
const ZTS_AF_INET6: c_int = 0x000a;
const ZTS_SOCK_STREAM: c_int = 0x0001;
const ZTS_SOCK_DGRAM: c_int = 0x0002;
const ZTS_IP_MAX_STR_LEN: usize = 46;

const ZTS_SHUT_WR: c_int = 0x1;
const ZTS_SHUT_RDWR: c_int = 0x2;

const ZTS_POLLIN: c_short = 0x001;
const ZTS_POLLOUT: c_short = 0x002;
const ZTS_POLLERR: c_short = 0x004;
const ZTS_POLLNVAL: c_short = 0x008;

#[cfg(target_os = "windows")]
mod zts_err {
    use std::ffi::c_int;
    pub const EINTR: c_int = 4;
    pub const EAGAIN: c_int = 11;
    pub const EACCES: c_int = 13;
    pub const EALREADY: c_int = 103;
    pub const ECONNABORTED: c_int = 106;
    pub const ECONNREFUSED: c_int = 107;
    pub const ECONNRESET: c_int = 108;
    pub const EHOSTUNREACH: c_int = 110;
    pub const EINPROGRESS: c_int = 112;
    pub const EISCONN: c_int = 113;
    pub const ENETDOWN: c_int = 116;
    pub const ENETUNREACH: c_int = 118;
    pub const ETIMEDOUT: c_int = 138;
    pub const EWOULDBLOCK: c_int = 140;
}

#[cfg(target_os = "macos")]
mod zts_err {
    use std::ffi::c_int;
    pub const EINTR: c_int = 4;
    pub const EACCES: c_int = 13;
    pub const EAGAIN: c_int = 35;
    pub const EWOULDBLOCK: c_int = 35;
    pub const EINPROGRESS: c_int = 36;
    pub const EALREADY: c_int = 37;
    pub const ENETDOWN: c_int = 50;
    pub const ENETUNREACH: c_int = 51;
    pub const ECONNABORTED: c_int = 53;
    pub const ECONNRESET: c_int = 54;
    pub const EISCONN: c_int = 56;
    pub const ETIMEDOUT: c_int = 60;
    pub const ECONNREFUSED: c_int = 61;
    pub const EHOSTUNREACH: c_int = 65;
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod zts_err {
    use std::ffi::c_int;
    pub const EINTR: c_int = 4;
    pub const EAGAIN: c_int = 11;
    pub const EWOULDBLOCK: c_int = 11;
    pub const EACCES: c_int = 13;
    pub const ENETDOWN: c_int = 100;
    pub const ENETUNREACH: c_int = 101;
    pub const ECONNABORTED: c_int = 103;
    pub const ECONNRESET: c_int = 104;
    pub const EISCONN: c_int = 106;
    pub const ETIMEDOUT: c_int = 110;
    pub const ECONNREFUSED: c_int = 111;
    pub const EHOSTUNREACH: c_int = 113;
    pub const EALREADY: c_int = 114;
    pub const EINPROGRESS: c_int = 115;
}

const ZTS_NETWORK_STATUS_REQUESTING_CONFIGURATION: c_int = 0;
const ZTS_NETWORK_STATUS_OK: c_int = 1;
const ZTS_NETWORK_STATUS_ACCESS_DENIED: c_int = 2;
const ZTS_NETWORK_STATUS_NOT_FOUND: c_int = 3;
const ZTS_NETWORK_STATUS_PORT_ERROR: c_int = 4;
const ZTS_NETWORK_STATUS_CLIENT_TOO_OLD: c_int = 5;

const ZTS_ID_STR_BUF_LEN: usize = 384;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct ZtsPollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

#[repr(C, align(4))]
#[derive(Clone, Copy)]
struct ZtsSockAddrIn {
    sin_len: u8,
    sin_family: u8,
    sin_port: u16,
    sin_addr: u32,
    sin_zero: [u8; 8],
}

#[repr(C, align(4))]
#[derive(Clone, Copy)]
struct ZtsSockAddrIn6 {
    sin6_len: u8,
    sin6_family: u8,
    sin6_port: u16,
    sin6_flowinfo: u32,
    sin6_addr: [u8; 16],
    sin6_scope_id: u32,
}

#[derive(Clone, Copy)]
enum ZtsSockAddrBuf {
    V4(ZtsSockAddrIn),
    V6(ZtsSockAddrIn6),
}

impl ZtsSockAddrBuf {
    fn from_ip_port(ip: IpAddr, port: u16) -> Self {
        match ip {
            IpAddr::V4(v4) => Self::V4(ZtsSockAddrIn {
                sin_len: std::mem::size_of::<ZtsSockAddrIn>() as u8,
                sin_family: ZTS_AF_INET as u8,
                sin_port: port.to_be(),
                sin_addr: u32::from_ne_bytes(v4.octets()),
                sin_zero: [0u8; 8],
            }),
            IpAddr::V6(v6) => Self::V6(ZtsSockAddrIn6 {
                sin6_len: std::mem::size_of::<ZtsSockAddrIn6>() as u8,
                sin6_family: ZTS_AF_INET6 as u8,
                sin6_port: port.to_be(),
                sin6_flowinfo: 0,
                sin6_addr: v6.octets(),
                sin6_scope_id: 0,
            }),
        }
    }

    fn family(&self) -> c_int {
        match self {
            Self::V4(_) => ZTS_AF_INET,
            Self::V6(_) => ZTS_AF_INET6,
        }
    }

    fn as_ptr_and_len(&self) -> (*const c_void, u32) {
        match self {
            Self::V4(v4) => (
                v4 as *const ZtsSockAddrIn as *const c_void,
                std::mem::size_of::<ZtsSockAddrIn>() as u32,
            ),
            Self::V6(v6) => (
                v6 as *const ZtsSockAddrIn6 as *const c_void,
                std::mem::size_of::<ZtsSockAddrIn6>() as u32,
            ),
        }
    }
}

#[derive(Clone, Copy)]
struct LibZtApi {
    zts_id_new: unsafe extern "C" fn(*mut c_char, *mut c_uint) -> c_int,
    zts_init_from_storage: unsafe extern "C" fn(*const c_char) -> c_int,
    zts_init_set_event_handler:
        Option<unsafe extern "C" fn(unsafe extern "C" fn(*mut c_void)) -> c_int>,
    zts_init_allow_secondary_port: unsafe extern "C" fn(c_uint) -> c_int,
    zts_init_allow_net_cache: unsafe extern "C" fn(c_uint) -> c_int,
    zts_init_allow_peer_cache: unsafe extern "C" fn(c_uint) -> c_int,
    zts_node_start: unsafe extern "C" fn() -> c_int,
    zts_node_is_online: unsafe extern "C" fn() -> c_int,
    zts_node_get_id: unsafe extern "C" fn() -> u64,
    zts_net_join: unsafe extern "C" fn(u64) -> c_int,
    zts_net_transport_is_ready: unsafe extern "C" fn(u64) -> c_int,
    zts_net_get_status: unsafe extern "C" fn(u64) -> c_int,
    zts_addr_is_assigned: unsafe extern "C" fn(u64, c_uint) -> c_int,
    zts_addr_get_str: unsafe extern "C" fn(u64, c_uint, *mut c_char, c_uint) -> c_int,
    zts_bsd_socket: unsafe extern "C" fn(c_int, c_int, c_int) -> c_int,
    zts_bsd_connect: unsafe extern "C" fn(c_int, *const c_void, u32) -> c_int,
    zts_bsd_sendto:
        unsafe extern "C" fn(c_int, *const c_void, usize, c_int, *const c_void, u32) -> ZtsSsize,
    zts_set_no_delay: unsafe extern "C" fn(c_int, c_int) -> c_int,
    zts_set_keepalive: unsafe extern "C" fn(c_int, c_int) -> c_int,
    zts_set_blocking: unsafe extern "C" fn(c_int, c_int) -> c_int,
    zts_bsd_poll: unsafe extern "C" fn(*mut ZtsPollFd, c_uint, c_int) -> c_int,
    zts_bsd_read: unsafe extern "C" fn(c_int, *mut c_void, usize) -> ZtsSsize,
    zts_bsd_write: unsafe extern "C" fn(c_int, *const c_void, usize) -> ZtsSsize,
    zts_bsd_shutdown: unsafe extern "C" fn(c_int, c_int) -> c_int,
    zts_bsd_close: unsafe extern "C" fn(c_int) -> c_int,
    zts_get_last_socket_error: unsafe extern "C" fn(c_int) -> c_int,
    zts_errno_addr: Option<usize>,
}

impl LibZtApi {
    /// Resolves the libzt functions Glyph uses.
    ///
    /// # Safety
    /// `lib` must be a libzt build whose exported functions have the C signatures declared
    /// here (transcribed by hand from `ZeroTierSockets.h`; there is no generated binding, so a
    /// library with a different ABI would be called incorrectly). `lib` is `'static`, which
    /// keeps every copied function pointer valid.
    unsafe fn load_from(lib: &'static Library) -> Result<Self> {
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let s = lib
                    .get::<$ty>(concat!($name, "\0").as_bytes())
                    .with_context(|| format!("Missing required libzt symbol `{}`", $name))?;
                *s
            }};
        }

        let zts_errno_addr = lib
            .get::<*const c_int>(b"zts_errno\0")
            .ok()
            .map(|sym| (*sym) as usize)
            .filter(|addr| *addr != 0);

        Ok(Self {
            zts_id_new: sym!(
                "zts_id_new",
                unsafe extern "C" fn(*mut c_char, *mut c_uint) -> c_int
            ),
            zts_init_from_storage: sym!(
                "zts_init_from_storage",
                unsafe extern "C" fn(*const c_char) -> c_int
            ),
            zts_init_set_event_handler: lib
                .get::<unsafe extern "C" fn(unsafe extern "C" fn(*mut c_void)) -> c_int>(
                    b"zts_init_set_event_handler\0",
                )
                .ok()
                .map(|s| *s),
            zts_init_allow_secondary_port: sym!(
                "zts_init_allow_secondary_port",
                unsafe extern "C" fn(c_uint) -> c_int
            ),
            zts_init_allow_net_cache: sym!(
                "zts_init_allow_net_cache",
                unsafe extern "C" fn(c_uint) -> c_int
            ),
            zts_init_allow_peer_cache: sym!(
                "zts_init_allow_peer_cache",
                unsafe extern "C" fn(c_uint) -> c_int
            ),
            zts_node_start: sym!("zts_node_start", unsafe extern "C" fn() -> c_int),
            zts_node_is_online: sym!("zts_node_is_online", unsafe extern "C" fn() -> c_int),
            zts_node_get_id: sym!("zts_node_get_id", unsafe extern "C" fn() -> u64),
            zts_net_join: sym!("zts_net_join", unsafe extern "C" fn(u64) -> c_int),
            zts_net_transport_is_ready: sym!(
                "zts_net_transport_is_ready",
                unsafe extern "C" fn(u64) -> c_int
            ),
            zts_net_get_status: sym!("zts_net_get_status", unsafe extern "C" fn(u64) -> c_int),
            zts_addr_is_assigned: sym!(
                "zts_addr_is_assigned",
                unsafe extern "C" fn(u64, c_uint) -> c_int
            ),
            zts_addr_get_str: sym!(
                "zts_addr_get_str",
                unsafe extern "C" fn(u64, c_uint, *mut c_char, c_uint) -> c_int
            ),
            zts_bsd_socket: sym!(
                "zts_bsd_socket",
                unsafe extern "C" fn(c_int, c_int, c_int) -> c_int
            ),
            zts_bsd_connect: sym!(
                "zts_bsd_connect",
                unsafe extern "C" fn(c_int, *const c_void, u32) -> c_int
            ),
            zts_bsd_sendto: sym!(
                "zts_bsd_sendto",
                unsafe extern "C" fn(
                    c_int,
                    *const c_void,
                    usize,
                    c_int,
                    *const c_void,
                    u32,
                ) -> ZtsSsize
            ),
            zts_set_no_delay: sym!(
                "zts_set_no_delay",
                unsafe extern "C" fn(c_int, c_int) -> c_int
            ),
            zts_set_keepalive: sym!(
                "zts_set_keepalive",
                unsafe extern "C" fn(c_int, c_int) -> c_int
            ),
            zts_set_blocking: sym!(
                "zts_set_blocking",
                unsafe extern "C" fn(c_int, c_int) -> c_int
            ),
            zts_bsd_poll: sym!(
                "zts_bsd_poll",
                unsafe extern "C" fn(*mut ZtsPollFd, c_uint, c_int) -> c_int
            ),
            zts_bsd_read: sym!(
                "zts_bsd_read",
                unsafe extern "C" fn(c_int, *mut c_void, usize) -> ZtsSsize
            ),
            zts_bsd_write: sym!(
                "zts_bsd_write",
                unsafe extern "C" fn(c_int, *const c_void, usize) -> ZtsSsize
            ),
            zts_bsd_shutdown: sym!(
                "zts_bsd_shutdown",
                unsafe extern "C" fn(c_int, c_int) -> c_int
            ),
            zts_bsd_close: sym!("zts_bsd_close", unsafe extern "C" fn(c_int) -> c_int),
            zts_get_last_socket_error: sym!(
                "zts_get_last_socket_error",
                unsafe extern "C" fn(c_int) -> c_int
            ),
            zts_errno_addr,
        })
    }

    /// Reads libzt's process-wide `zts_errno`. Only meaningful while [`ZT_SOCKET_CALL_LOCK`] is
    /// held and directly after the failed call it describes.
    fn last_zts_errno_locked(&self) -> c_int {
        if let Some(addr) = self.zts_errno_addr {
            // SAFETY: `addr` is the address of libzt's exported `int zts_errno`, resolved from
            // a library that is leaked and therefore never unloaded, so it stays valid and
            // aligned for the life of the process. libzt may store to it from another thread,
            // so it is read as an atomic (same size and alignment as `c_int`) rather than
            // through a plain reference.
            let global_err = unsafe { std::sync::atomic::AtomicI32::from_ptr(addr as *mut i32) }
                .load(std::sync::atomic::Ordering::Relaxed);
            if global_err > 0 {
                return global_err;
            }
        }
        0
    }

    /// Runs one short, non-blocking libzt socket call while holding [`ZT_SOCKET_CALL_LOCK`].
    fn socket_call<R>(&self, call: impl FnOnce() -> R) -> R {
        let _guard = ZT_SOCKET_CALL_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        call()
    }

    /// Runs one short, non-blocking libzt socket call and, if `failed` says it failed, reads
    /// the error for `fd` before any other Glyph thread can make a socket call. Returns the
    /// call's result and the errno (0 when the call succeeded or no error is recorded).
    fn socket_call_errno<R>(
        &self,
        fd: c_int,
        call: impl FnOnce() -> R,
        failed: impl FnOnce(&R) -> bool,
    ) -> (R, c_int) {
        let _guard = ZT_SOCKET_CALL_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ret = call();
        if !failed(&ret) {
            return (ret, 0);
        }
        // SAFETY: `zts_get_last_socket_error` only reads the socket option of `fd`; libzt
        // returns an error code for descriptors it does not know.
        let sock_err = unsafe { (self.zts_get_last_socket_error)(fd) };
        let errno = if sock_err > 0 {
            sock_err
        } else {
            self.last_zts_errno_locked()
        };
        (ret, errno)
    }

    /// The pending error of socket `fd` alone (`SO_ERROR`), never the shared `zts_errno`.
    /// Used after `zts_bsd_poll`, which blocks and therefore cannot run under the lock.
    fn socket_error_only(&self, fd: c_int) -> c_int {
        // SAFETY: see `socket_call_errno`.
        self.socket_call(|| unsafe { (self.zts_get_last_socket_error)(fd) })
            .max(0)
    }
}

/// libzt reports most socket failures through `zts_errno`, a single `int` shared by every
/// thread in the process, so with two ZeroTier connections open one thread could read the
/// error left by another thread's call. Every libzt socket call Glyph makes that returns
/// immediately (sockets are non-blocking) runs under this lock together with the errno read
/// that follows it, which makes the pair atomic with respect to Glyph's own threads.
///
/// Limits the library imposes: `zts_bsd_poll` waits, so it runs outside the lock and its
/// failures are classified from the socket's own `SO_ERROR` only; and libzt's internal threads
/// are not under Glyph's control.
static ZT_SOCKET_CALL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Owns a libzt socket for its whole life and closes it when dropped: when the connect future
/// is dropped, when the bridge thread cannot be started, or when that thread ends. The
/// descriptor therefore cannot leak on any of those paths.
struct ZtFdGuard {
    api: LibZtApi,
    fd: c_int,
}

impl Drop for ZtFdGuard {
    fn drop(&mut self) {
        let (api, fd) = (self.api, self.fd);
        // SAFETY: `fd` came from `zts_bsd_socket` and the guard is its only owner, so this
        // is the only close.
        api.socket_call(|| unsafe {
            let _ = (api.zts_bsd_close)(fd);
        });
    }
}

#[repr(C)]
struct ZtsEventMsgHeader {
    event_code: i16,
    node: *const c_void,
    network: *const u64,
    netif: *const u64,
}

#[derive(Default)]
struct ZtEventTracker {
    ok_networks: HashSet<u64>,
    denied_networks: HashSet<u64>,
    ready_netifs: HashSet<u64>,
}

static LIBZT_API: OnceLock<std::result::Result<LibZtApi, String>> = OnceLock::new();
static RUNNING_NODE_ID: OnceLock<String> = OnceLock::new();
static ZT_RUNTIME: OnceLock<Mutex<ZtNodeState>> = OnceLock::new();
static ZT_EVENTS: OnceLock<std::sync::Mutex<ZtEventTracker>> = OnceLock::new();

fn zt_events() -> &'static std::sync::Mutex<ZtEventTracker> {
    ZT_EVENTS.get_or_init(|| std::sync::Mutex::new(ZtEventTracker::default()))
}

fn is_network_access_denied(api: &LibZtApi, net_id: u64) -> bool {
    // SAFETY: a status query taking the network id by value; no pointers involved.
    if unsafe { (api.zts_net_get_status)(net_id) } == ZTS_NETWORK_STATUS_ACCESS_DENIED {
        return true;
    }
    zt_events()
        .lock()
        .map(|g| g.denied_networks.contains(&net_id))
        .unwrap_or(false)
}

// Event codes from libzt's `zts_event_t` (ZeroTierSockets.h).
const ZTS_EVENT_NETWORK_OK: i32 = 213;
const ZTS_EVENT_NETWORK_ACCESS_DENIED: i32 = 214;
const ZTS_EVENT_NETWORK_READY_IP4: i32 = 215;
const ZTS_EVENT_NETWORK_READY_IP4_IP6: i32 = 217;

/// Event handler registered with `zts_init_set_event_handler`.
///
/// # Safety
/// libzt calls this from its own callback thread with either null or a pointer to a
/// `zts_event_msg_t` that stays valid for the duration of the call. `ZtsEventMsgHeader`
/// mirrors the leading fields of that struct; the `network` and `netif` pointers, when not
/// null, point at structs whose first field is the 64-bit network id.
unsafe extern "C" fn glyph_zt_event_callback(msg: *mut c_void) {
    if msg.is_null() {
        return;
    }
    // SAFETY: non-null and valid for this call, per the contract above.
    let hdr = &*(msg as *const ZtsEventMsgHeader);
    let code = hdr.event_code as i32;
    // SAFETY: each pointer is checked for null and, per the contract above, addresses a struct
    // that begins with a `u64` network id.
    let net_id = if !hdr.network.is_null() {
        Some(*hdr.network)
    } else if !hdr.netif.is_null() {
        Some(*hdr.netif)
    } else {
        None
    };

    if let Some(nid) = net_id {
        if let Ok(mut tracker) = zt_events().lock() {
            match code {
                ZTS_EVENT_NETWORK_OK => {
                    tracker.ok_networks.insert(nid);
                    tracker.denied_networks.remove(&nid);
                }
                ZTS_EVENT_NETWORK_ACCESS_DENIED => {
                    tracker.denied_networks.insert(nid);
                    tracker.ok_networks.remove(&nid);
                }
                ZTS_EVENT_NETWORK_READY_IP4..=ZTS_EVENT_NETWORK_READY_IP4_IP6 => {
                    tracker.ready_netifs.insert(nid);
                }
                _ => {}
            }
        }
    }
    log::debug!("ZeroTier event code={code} net={net_id:?}");
}

#[derive(Default)]
struct ZtNodeState {
    /// Set once the node has been seen online; empty until then.
    node_id_hex: String,
    joined_networks: HashSet<u64>,
}

/// Which one-time libzt startup calls have succeeded in this process.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ZtStartFlags {
    /// `zts_init_*` has succeeded. libzt accepts those calls only before the node starts.
    initialized: bool,
    /// `zts_node_start` has succeeded. The node then runs for the rest of the process,
    /// whether or not it has reached the root servers yet.
    started: bool,
}

/// Guards the startup calls and records their outcome. It is a blocking mutex taken inside the
/// blocking task that makes the calls, so the record is updated even if the async caller is
/// cancelled while that task is still running.
static ZT_START: std::sync::Mutex<ZtStartFlags> = std::sync::Mutex::new(ZtStartFlags {
    initialized: false,
    started: false,
});

/// Runs whichever startup calls have not succeeded yet, recording each success immediately.
///
/// A failure after `init` (or a later timeout waiting for the root servers) therefore leaves a
/// state from which the next connection attempt resumes; it never initialises or starts a node
/// that is already running, which libzt rejects until the app is restarted.
fn run_zt_startup_steps(
    flags: &mut ZtStartFlags,
    init: impl FnOnce() -> Result<()>,
    start: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if !flags.initialized {
        init()?;
        flags.initialized = true;
    }
    if !flags.started {
        start()?;
        flags.started = true;
    }
    Ok(())
}

fn embedded_libzt_bytes() -> Option<&'static [u8]> {
    #[cfg(glyph_embedded_libzt)]
    {
        Some(include_bytes!(env!("GLYPH_RESOLVED_LIBZT_PATH")))
    }
    #[cfg(not(glyph_embedded_libzt))]
    {
        None
    }
}

fn shared_lib_extension() -> &'static str {
    if cfg!(target_os = "windows") {
        "dll"
    } else if cfg!(target_os = "macos") {
        "dylib"
    } else {
        "so"
    }
}

fn glyph_data_dir() -> Result<PathBuf> {
    let proj = ProjectDirs::from("com", "glyph", "Glyph")
        .ok_or_else(|| anyhow!("Unable to determine OS application data directory"))?;
    let dir = proj.data_local_dir().to_path_buf();
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn sha256_of(bytes: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().to_vec()
}

/// `true` when the file at `path` has exactly the SHA-256 `expected`.
fn file_has_sha256(path: &Path, expected: &[u8]) -> bool {
    fs::read(path)
        .map(|on_disk| sha256_of(&on_disk) == expected)
        .unwrap_or(false)
}

/// Writes the embedded library into `native_dir` (unless an intact copy is already there) and
/// returns its path.
///
/// The cached copy sits in a directory the user can write to and is about to be loaded as
/// code, so it is trusted only if its SHA-256 equals that of the embedded bytes. A size check
/// would accept a same-length replacement or a corrupted file; a mismatching file is
/// overwritten, and if it cannot be, loading is refused.
fn materialize_embedded_libzt_in(native_dir: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let digest = sha256_of(bytes);
    let short_hash: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();

    fs::create_dir_all(native_dir)?;

    let ext = shared_lib_extension();
    let target_path = native_dir.join(format!("libzt-{short_hash}.{ext}"));

    if file_has_sha256(&target_path, &digest) {
        return Ok(target_path);
    }
    if target_path.exists() {
        log::warn!(
            "Cached ZeroTier runtime {} does not match the embedded library; rewriting it",
            target_path.display()
        );
    }

    let tmp_path = native_dir.join(format!(
        "libzt-{short_hash}.{}.{}.tmp",
        std::process::id(),
        ext
    ));
    fs::write(&tmp_path, bytes).with_context(|| {
        format!(
            "Failed to stage embedded ZeroTier runtime at {}",
            tmp_path.display()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755));
    }

    let renamed = fs::rename(&tmp_path, &target_path);
    if renamed.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    // Whether or not the rename worked (another Glyph process may hold the file open, or may
    // have just written it), what counts is what is on disk now.
    if !file_has_sha256(&target_path, &digest) {
        let detail = renamed.err().map(|e| format!(": {e}")).unwrap_or_default();
        return Err(anyhow!(
            "The ZeroTier runtime at {} does not match the library built into Glyph and could not be replaced{detail}. Close other Glyph windows, delete that file and try again.",
            target_path.display()
        ));
    }

    Ok(target_path)
}

fn materialize_embedded_libzt(bytes: &[u8]) -> Result<PathBuf> {
    materialize_embedded_libzt_in(&glyph_data_dir()?.join("native"), bytes)
}

/// Decides whether a `GLYPH_LIBZT_PATH` override may be used. `Ok(None)` means it is not set.
///
/// The variable replaces native code that runs inside the process holding the unlocked vault.
/// Debug builds accept any path, for development. Release builds accept only an absolute path:
/// a relative one would be resolved against the working directory, or by the OS loader's
/// search order, which is how a planted library gets loaded.
fn libzt_override_path(raw: Option<&str>, release_build: bool) -> Result<Option<PathBuf>> {
    let Some(value) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let path = PathBuf::from(value);
    if release_build && !path.is_absolute() {
        return Err(anyhow!(
            "GLYPH_LIBZT_PATH is set to `{value}`, which is not an absolute path. Release builds of Glyph only load a ZeroTier library from an absolute path; unset the variable to use the built-in one."
        ));
    }
    Ok(Some(path))
}

/// Absolute locations where a separately installed libzt may live, for builds that embed none.
/// Never a bare file name: that would hand the choice to the OS loader's search path.
fn candidate_external_libzt_paths() -> Vec<PathBuf> {
    let ext = shared_lib_extension();
    let filename = format!("libzt.{ext}");

    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent().filter(|d| d.is_absolute()) {
            candidates.push(exe_dir.join(&filename));
            candidates.push(exe_dir.join("../Resources").join(&filename));
        }
    }
    if cfg!(target_os = "macos") {
        candidates.push(PathBuf::from("/opt/homebrew/lib/libzt.dylib"));
        candidates.push(PathBuf::from("/usr/local/lib/libzt.dylib"));
    } else if cfg!(target_os = "linux") {
        candidates.push(PathBuf::from("/usr/local/lib/libzt.so"));
        candidates.push(PathBuf::from("/usr/lib/libzt.so"));
    }
    candidates
}

fn ensure_libzt_loaded() -> Result<LibZtApi> {
    let cached = LIBZT_API.get_or_init(|| {
        let load_from_path = |path: &Path| -> Result<LibZtApi> {
            // SAFETY: loading a shared library runs its initialisers. `path` is either the
            // embedded libzt whose SHA-256 was verified just before this call, an explicit
            // user override that was validated and logged, or an absolute install location;
            // it is never a bare name resolved through the loader's search path.
            let lib = unsafe { Library::new(path) }
                .with_context(|| format!("Failed to load ZeroTier library {}", path.display()))?;
            // Leaked on purpose: the function pointers and the `zts_errno` address copied out
            // of it must stay valid for the rest of the process.
            let leaked: &'static Library = Box::leak(Box::new(lib));
            // SAFETY: the signatures in `LibZtApi::load_from` are transcribed from libzt's
            // ZeroTierSockets.h; see the note on that function.
            unsafe { LibZtApi::load_from(leaked) }
        };

        let override_raw = std::env::var("GLYPH_LIBZT_PATH").ok();
        match libzt_override_path(override_raw.as_deref(), !cfg!(debug_assertions)) {
            Ok(Some(explicit)) => {
                log::warn!(
                    "Loading the ZeroTier runtime from GLYPH_LIBZT_PATH={} instead of the built-in library",
                    explicit.display()
                );
                return load_from_path(&explicit).map_err(|e| format!("{e:#}"));
            }
            Ok(None) => {}
            Err(e) => {
                log::error!("{e:#}");
                return Err(format!("{e:#}"));
            }
        }

        if let Some(bytes) = embedded_libzt_bytes() {
            return materialize_embedded_libzt(bytes)
                .and_then(|p| load_from_path(&p))
                .map_err(|e| format!("{e:#}"));
        }

        let mut last_err = String::from("no candidate location exists");
        for path in candidate_external_libzt_paths() {
            if !path.is_file() {
                continue;
            }
            log::info!("Loading the ZeroTier runtime from {}", path.display());
            match load_from_path(&path) {
                Ok(api) => return Ok(api),
                Err(err) => last_err = format!("{err:#}"),
            }
        }

        Err(format!(
            "Built-in ZeroTier runtime (`libzt`) is not bundled in this build and was not found next to the executable or in the system library directories ({last_err}). Set GLYPH_LIBZT_PATH to an absolute path or build with GLYPH_LIBZT_EMBED_PATH."
        ))
    });

    cached.as_ref().copied().map_err(|msg| anyhow!("{msg}"))
}

/// Parses and validates a 16-hex-character ZeroTier Network ID.
pub fn parse_network_id(raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    let hex_part = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);

    if hex_part.len() != 16 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(anyhow!(
            "Invalid ZeroTier Network ID `{trimmed}`: expected 16 hexadecimal characters (e.g. 8056c2e21c000001)"
        ));
    }

    u64::from_str_radix(hex_part, 16)
        .with_context(|| format!("Failed to parse ZeroTier Network ID `{trimmed}`"))
}

fn parse_public_identity_node_id(public_identity: &str) -> Option<String> {
    let token = public_identity.trim().split(':').next()?;
    if token.len() == 10 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(token.to_ascii_lowercase())
    } else {
        None
    }
}

fn legacy_electron_zt_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(base) = BaseDirs::new() {
        for root in [base.config_dir(), base.data_dir()] {
            for app_name in ["glyph", "Glyph"] {
                let candidate = root.join(app_name).join("zt_node");
                if !dirs.contains(&candidate) {
                    dirs.push(candidate);
                }
            }
        }
    }
    dirs
}

/// Returns the 10-character hexadecimal ZeroTier Node ID of Glyph's built-in node if already
/// generated (or present from a previous Glyph v2/v3 session).
pub fn local_node_id_if_known() -> Option<String> {
    if let Some(running) = RUNNING_NODE_ID.get() {
        return Some(running.clone());
    }
    if let Ok(data_dir) = glyph_data_dir() {
        let v3_pub = data_dir.join("zt_node").join("identity.public");
        if let Ok(raw) = fs::read_to_string(v3_pub) {
            if let Some(id) = parse_public_identity_node_id(&raw) {
                return Some(id);
            }
        }
    }
    for legacy_dir in legacy_electron_zt_dirs() {
        let legacy_pub = legacy_dir.join("identity.public");
        if let Ok(raw) = fs::read_to_string(legacy_pub) {
            if let Some(id) = parse_public_identity_node_id(&raw) {
                return Some(id);
            }
        }
    }
    None
}

fn copy_dir_non_destructive(src: &Path, dst: &Path) -> Result<()> {
    if !src.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_non_destructive(&src_path, &dst_path)?;
        } else if file_type.is_file() && !dst_path.exists() {
            let bytes = fs::read(&src_path)?;
            write_restricted_file(&dst_path, &bytes)?;
        }
    }
    Ok(())
}

fn migrate_zt_node_dir(legacy_dir: &Path, target_dir: &Path) -> Result<bool> {
    let target_secret = target_dir.join("identity.secret");
    if target_secret.is_file() {
        return Ok(false);
    }
    let legacy_secret = legacy_dir.join("identity.secret");
    let secret_bytes = match fs::read(&legacy_secret) {
        Ok(b) if !b.is_empty() => b,
        _ => return Ok(false),
    };

    fs::create_dir_all(target_dir)?;
    write_restricted_file(&target_secret, &secret_bytes)?;

    let legacy_public = legacy_dir.join("identity.public");
    let target_public = target_dir.join("identity.public");
    if legacy_public.is_file() && !target_public.exists() {
        if let Ok(pub_bytes) = fs::read(&legacy_public) {
            let _ = fs::write(&target_public, pub_bytes);
        }
    }

    // The identity is what matters; cached network and peer state is rebuilt if a copy fails.
    for subdir in ["networks.d", "peers.d", "moons.d"] {
        if let Err(e) = copy_dir_non_destructive(&legacy_dir.join(subdir), &target_dir.join(subdir))
        {
            log::warn!(
                "ZeroTier migration: could not copy {subdir} from {}: {e:#}",
                legacy_dir.display()
            );
        }
    }

    Ok(true)
}

/// Returns the node storage directory, whether an identity was migrated from an older install,
/// and a message for each migration attempt that failed (so a new Node ID is never a surprise).
fn prepare_zt_storage_dir() -> Result<(PathBuf, bool, Vec<String>)> {
    let zt_dir = glyph_data_dir()?.join("zt_node");
    fs::create_dir_all(&zt_dir)?;

    let mut problems = Vec::new();
    if !zt_dir.join("identity.secret").is_file() {
        for legacy in legacy_electron_zt_dirs() {
            match migrate_zt_node_dir(&legacy, &zt_dir) {
                Ok(true) => return Ok((zt_dir, true, problems)),
                Ok(false) => {}
                Err(e) => {
                    log::warn!(
                        "Could not migrate ZeroTier identity from {}: {e:#}",
                        legacy.display()
                    );
                    problems.push(format!(
                        "Could not copy the ZeroTier identity from {} ({e}). If this node gets a new Node ID it must be authorized again.",
                        legacy.display()
                    ));
                }
            }
        }
    }

    Ok((zt_dir, false, problems))
}

fn emit_status(status_tx: Option<&mpsc::UnboundedSender<SessionEvent>>, msg: impl Into<String>) {
    if let Some(tx) = status_tx {
        let _ = tx.send(SessionEvent::Status(msg.into()));
    }
}

fn read_assigned_ip(api: &LibZtApi, net_id: u64, family: c_int) -> Option<String> {
    // SAFETY: a query taking two integers by value.
    let assigned = unsafe { (api.zts_addr_is_assigned)(net_id, family as c_uint) };
    if assigned != 1 {
        return None;
    }
    let mut buf = [0 as c_char; ZTS_IP_MAX_STR_LEN];
    // SAFETY: `buf` is writable for exactly the length passed, which libzt uses as its bound.
    let rc = unsafe {
        (api.zts_addr_get_str)(
            net_id,
            family as c_uint,
            buf.as_mut_ptr(),
            ZTS_IP_MAX_STR_LEN as c_uint,
        )
    };
    if rc != ZTS_ERR_OK {
        return None;
    }
    // Whatever libzt wrote, make sure the buffer ends in a NUL before reading it as a C string.
    buf[ZTS_IP_MAX_STR_LEN - 1] = 0;
    // SAFETY: `buf` is a live array that now certainly contains a NUL terminator.
    let ip = unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .trim()
        .to_string();
    if ip.is_empty() {
        None
    } else {
        Some(ip)
    }
}

async fn ensure_network_ready(
    net_id: u64,
    status_tx: Option<&mpsc::UnboundedSender<SessionEvent>>,
) -> Result<(LibZtApi, String)> {
    let api = ensure_libzt_loaded()?;
    let runtime = ZT_RUNTIME.get_or_init(|| Mutex::new(ZtNodeState::default()));
    let mut state = runtime.lock().await;

    let start_flags = *ZT_START
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !start_flags.started {
        let (zt_dir, migrated, migration_problems) = prepare_zt_storage_dir()?;
        if migrated {
            emit_status(
                status_tx,
                "Migrated authorized ZeroTier node identity from previous Glyph installation.",
            );
        }
        for problem in migration_problems {
            emit_status(status_tx, problem);
        }
        emit_status(status_tx, "Starting built-in ZeroTier node...");

        let storage_str = zt_dir.to_string_lossy().into_owned();
        let storage_cstr = CString::new(storage_str)
            .context("ZeroTier storage directory path contains an interior NUL byte")?;

        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut flags = ZT_START
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            run_zt_startup_steps(
                &mut flags,
                || {
                    // SAFETY: `storage_cstr` is a NUL-terminated path that outlives the call
                    // (libzt copies it). The `zts_init_*` functions are valid only before the
                    // node starts, which `ZT_START` guarantees: this closure runs at most
                    // once per process, and never after `zts_node_start` has succeeded.
                    unsafe {
                        let rc = (api.zts_init_from_storage)(storage_cstr.as_ptr());
                        if rc != ZTS_ERR_OK {
                            return Err(anyhow!("zts_init_from_storage failed with code {rc}"));
                        }
                        if let Some(set_cb) = api.zts_init_set_event_handler {
                            let _ = set_cb(glyph_zt_event_callback);
                        }
                        let _ = (api.zts_init_allow_secondary_port)(1);
                        let _ = (api.zts_init_allow_net_cache)(1);
                        let _ = (api.zts_init_allow_peer_cache)(1);
                    }
                    Ok(())
                },
                || {
                    // SAFETY: takes no arguments; called only after a successful init and,
                    // under `ZT_START`, at most once successfully per process.
                    let start_rc = unsafe { (api.zts_node_start)() };
                    if start_rc != ZTS_ERR_OK {
                        return Err(anyhow!("zts_node_start failed with code {start_rc}"));
                    }
                    Ok(())
                },
            )
        })
        .await
        .context("ZeroTier node startup task panicked")??;
    }

    if state.node_id_hex.is_empty() {
        if start_flags.started {
            // An earlier attempt started the node but gave up before it came online.
            emit_status(
                status_tx,
                "Waiting for the built-in ZeroTier node to come online...",
            );
        }
        let online_deadline = Instant::now() + Duration::from_secs(20);
        let mut node_id_num = 0u64;
        loop {
            // SAFETY: both are argument-less status queries on the started node.
            let online = unsafe { (api.zts_node_is_online)() == 1 };
            let cur_id = unsafe { (api.zts_node_get_id)() };
            if cur_id != 0 {
                node_id_num = cur_id;
            }
            if online && node_id_num != 0 {
                break;
            }
            if Instant::now() >= online_deadline {
                // The node stays running; `ZT_START` remembers that, so a retry in this
                // session waits here again instead of starting a second node.
                return Err(anyhow!(
                    "Built-in ZeroTier node timed out reaching ZeroTier root servers (check internet/UDP connectivity)"
                ));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }

        let node_hex = format!("{node_id_num:010x}");
        let _ = RUNNING_NODE_ID.set(node_hex.clone());
        state.node_id_hex = node_hex.clone();

        emit_status(
            status_tx,
            format!("Built-in ZeroTier node online (Node ID: {node_hex})."),
        );
    }

    let node_hex = state.node_id_hex.clone();
    let net_hex = format!("{net_id:016x}");

    // SAFETY (both queries): status calls on the started node taking the network id by value.
    let already_ready = state.joined_networks.contains(&net_id)
        && unsafe { (api.zts_net_transport_is_ready)(net_id) == 1 }
        && unsafe { (api.zts_net_get_status)(net_id) == ZTS_NETWORK_STATUS_OK }
        && !is_network_access_denied(&api, net_id)
        && (read_assigned_ip(&api, net_id, ZTS_AF_INET).is_some()
            || read_assigned_ip(&api, net_id, ZTS_AF_INET6).is_some());

    if already_ready {
        let ip = read_assigned_ip(&api, net_id, ZTS_AF_INET)
            .or_else(|| read_assigned_ip(&api, net_id, ZTS_AF_INET6))
            .unwrap_or_else(|| "assigned".to_string());
        emit_status(
            status_tx,
            format!("ZeroTier network {net_hex} active (Node ID: {node_hex}, IP: {ip})."),
        );
        return Ok((api, node_hex));
    }

    if !state.joined_networks.contains(&net_id) {
        emit_status(
            status_tx,
            format!("Joining ZeroTier network {net_hex} (Node ID: {node_hex})..."),
        );
        // SAFETY: takes the network id by value; the node has been started (checked above).
        let rc = unsafe { (api.zts_net_join)(net_id) };
        if rc != ZTS_ERR_OK {
            return Err(anyhow!(
                "Failed to join ZeroTier network {net_hex} (code {rc})"
            ));
        }
        state.joined_networks.insert(net_id);
    } else {
        emit_status(
            status_tx,
            format!("Waiting for ZeroTier network {net_hex} transport (Node ID: {node_hex})..."),
        );
    }

    let net_start = Instant::now();
    let net_deadline = net_start + Duration::from_secs(35);
    let mut warned_access_denied = false;
    let mut warned_requesting = false;

    loop {
        // SAFETY (this and the status query below): by-value status calls on the started node.
        let transport_ready = unsafe { (api.zts_net_transport_is_ready)(net_id) == 1 };
        let assigned_ip = read_assigned_ip(&api, net_id, ZTS_AF_INET)
            .or_else(|| read_assigned_ip(&api, net_id, ZTS_AF_INET6));
        let raw_status = unsafe { (api.zts_net_get_status)(net_id) };
        let net_status = if is_network_access_denied(&api, net_id) {
            ZTS_NETWORK_STATUS_ACCESS_DENIED
        } else {
            raw_status
        };
        let (seen_ok, seen_netif) = zt_events()
            .lock()
            .map(|g| {
                (
                    g.ok_networks.contains(&net_id),
                    g.ready_netifs.contains(&net_id),
                )
            })
            .unwrap_or((false, false));
        let is_adhoc = (net_id >> 56) == 0xff;
        let controller_settled = is_adhoc
            || (seen_ok && seen_netif && net_start.elapsed() >= Duration::from_millis(1200))
            || net_start.elapsed() >= Duration::from_secs(4);

        if transport_ready
            && assigned_ip.is_some()
            && net_status == ZTS_NETWORK_STATUS_OK
            && controller_settled
        {
            let ip = assigned_ip.unwrap_or_default();
            emit_status(
                status_tx,
                format!("ZeroTier network {net_hex} ready (IP: {ip}, Node ID: {node_hex})."),
            );
            return Ok((api, node_hex));
        }

        match net_status {
            ZTS_NETWORK_STATUS_NOT_FOUND => {
                state.joined_networks.remove(&net_id);
                return Err(anyhow!(
                    "ZeroTier network {net_hex} was not found. Verify the 16-character Network ID."
                ));
            }
            ZTS_NETWORK_STATUS_PORT_ERROR => {
                return Err(anyhow!(
                    "ZeroTier virtual port error while joining network {net_hex}."
                ));
            }
            ZTS_NETWORK_STATUS_CLIENT_TOO_OLD => {
                return Err(anyhow!(
                    "ZeroTier controller rejected client version on network {net_hex}."
                ));
            }
            ZTS_NETWORK_STATUS_ACCESS_DENIED if !warned_access_denied => {
                warned_access_denied = true;
                emit_status(
                    status_tx,
                    format!(
                        "ZeroTier network {net_hex}: authorization required — authorize Node ID {node_hex} in ZeroTier Central..."
                    ),
                );
            }
            ZTS_NETWORK_STATUS_REQUESTING_CONFIGURATION if !warned_requesting => {
                warned_requesting = true;
                emit_status(
                    status_tx,
                    format!("Requesting ZeroTier network configuration for {net_hex}..."),
                );
            }
            _ => {}
        }

        if Instant::now() >= net_deadline {
            if net_status == ZTS_NETWORK_STATUS_ACCESS_DENIED {
                return Err(anyhow!(
                    "ZeroTier access denied on network {net_hex}. Authorize Glyph Node ID {node_hex} in ZeroTier Central (https://my.zerotier.com) and retry."
                ));
            }
            if transport_ready || net_status == ZTS_NETWORK_STATUS_OK {
                return Err(anyhow!(
                    "Joined ZeroTier network {net_hex}, but no managed IPv4/IPv6 address was assigned to Node ID {node_hex}. Verify authorization and IP auto-assign in ZeroTier Central."
                ));
            }
            return Err(anyhow!(
                "Timed out waiting for ZeroTier network {net_hex} configuration (Node ID: {node_hex}, status={net_status}). Make sure Node ID {node_hex} is authorized in ZeroTier Central."
            ));
        }

        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn resolve_zt_target_ip(host: &str, port: u16) -> Result<IpAddr> {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok(ip);
    }

    let mut addrs = tokio::net::lookup_host((trimmed, port))
        .await
        .with_context(|| format!("Unable to resolve ZeroTier target host `{trimmed}`"))?;
    let sock_addr = addrs
        .next()
        .ok_or_else(|| anyhow!("No IP addresses resolved for `{trimmed}`"))?;
    Ok(sock_addr.ip())
}

fn describe_zts_errno(errno: c_int) -> &'static str {
    match errno {
        zts_err::EACCES => "permission denied",
        zts_err::ENETDOWN => "ZeroTier virtual network is down",
        zts_err::ENETUNREACH => "ZeroTier network unreachable",
        zts_err::ECONNABORTED => "connection aborted (ZeroTier peer did not respond to TCP SYN)",
        zts_err::ECONNRESET => "connection reset by peer",
        zts_err::ETIMEDOUT => "connection timed out",
        zts_err::ECONNREFUSED => "connection refused by remote host",
        zts_err::EHOSTUNREACH => {
            "ZeroTier peer unreachable (verify remote host is online on the same ZeroTier network)"
        }
        _ => "socket connection failed",
    }
}

fn is_would_block_errno(errno: c_int) -> bool {
    errno == 0
        || errno == zts_err::EAGAIN
        || errno == zts_err::EWOULDBLOCK
        || errno == zts_err::EINPROGRESS
        || errno == zts_err::EALREADY
        || errno == zts_err::EINTR
}

fn connect_zt_tcp_nonblocking(
    api: LibZtApi,
    net_id: u64,
    target_ip: IpAddr,
    port: u16,
    overall_timeout: Duration,
) -> std::result::Result<ZtFdGuard, c_int> {
    let saddr = ZtsSockAddrBuf::from_ip_port(target_ip, port);
    let family = saddr.family();
    let (sa_ptr, sa_len) = saddr.as_ptr_and_len();
    let overall_deadline = Instant::now() + overall_timeout;
    let mut last_errno = zts_err::ETIMEDOUT;

    while Instant::now() < overall_deadline {
        if is_network_access_denied(&api, net_id) {
            return Err(zts_err::EACCES);
        }

        // SAFETY: plain integer arguments; returns a descriptor or a negative error.
        let fd = api.socket_call(|| unsafe { (api.zts_bsd_socket)(family, ZTS_SOCK_STREAM, 0) });
        if fd < 0 {
            return Err(zts_err::ENETDOWN);
        }
        // From here every exit either returns the guard or drops it, which closes the socket.
        let sock = ZtFdGuard { api, fd };
        // SAFETY: `fd` is the open socket created above; the arguments are plain integers.
        let nonblocking_rc = api.socket_call(|| unsafe {
            let _ = (api.zts_set_no_delay)(fd, 1);
            let _ = (api.zts_set_keepalive)(fd, 1);
            (api.zts_set_blocking)(fd, 0)
        });
        if nonblocking_rc != ZTS_ERR_OK {
            // Everything below, and the bridge thread, assumes calls on this socket return at
            // once; a blocking socket would stall them (and the shared call lock).
            last_errno = zts_err::ENETDOWN;
            drop(sock);
            if Instant::now() < overall_deadline {
                std::thread::sleep(Duration::from_millis(200));
            }
            continue;
        }

        // SAFETY: `sa_ptr`/`sa_len` describe `saddr`, a correctly laid out sockaddr for
        // `family` that lives until the end of this function; `fd` is open and non-blocking.
        let (rc, init_err) = api.socket_call_errno(
            fd,
            || unsafe { (api.zts_bsd_connect)(fd, sa_ptr, sa_len) },
            |rc| *rc != ZTS_ERR_OK,
        );
        if rc == ZTS_ERR_OK || init_err == zts_err::EISCONN {
            return Ok(sock);
        }
        if !is_would_block_errno(init_err) {
            last_errno = init_err;
            drop(sock);
            if init_err == zts_err::ECONNREFUSED {
                return Err(zts_err::ECONNREFUSED);
            }
            if Instant::now() < overall_deadline {
                std::thread::sleep(Duration::from_millis(200));
            }
            continue;
        }

        let attempt_deadline = (Instant::now() + Duration::from_millis(6500)).min(overall_deadline);

        while Instant::now() < attempt_deadline {
            if is_network_access_denied(&api, net_id) {
                return Err(zts_err::EACCES);
            }

            let mut pfd = ZtsPollFd {
                fd,
                events: ZTS_POLLOUT | ZTS_POLLERR,
                revents: 0,
            };
            // SAFETY: `pfd` is one valid, exclusively borrowed `zts_pollfd` and the count is 1.
            // Not under the call lock: this waits up to 150 ms.
            let poll_rc = unsafe { (api.zts_bsd_poll)(&mut pfd, 1, 150) };
            if poll_rc < 0 {
                let err = api.socket_error_only(fd);
                if !is_would_block_errno(err) {
                    last_errno = err;
                    break;
                }
                continue;
            }

            if (pfd.revents & (ZTS_POLLOUT | ZTS_POLLERR | ZTS_POLLNVAL)) != 0 {
                let so_err = api.socket_error_only(fd);
                if (pfd.revents & ZTS_POLLOUT) != 0
                    && (pfd.revents & ZTS_POLLERR) == 0
                    && (so_err == 0 || so_err == zts_err::EISCONN)
                {
                    return Ok(sock);
                }
                if so_err == zts_err::ECONNREFUSED {
                    return Err(zts_err::ECONNREFUSED);
                }
                if so_err > 0 && !is_would_block_errno(so_err) {
                    last_errno = so_err;
                    break;
                }
            }
        }

        drop(sock);
        if Instant::now() < overall_deadline {
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    Err(last_errno)
}

/// Sends optional TCP/UDP port-knock packets through the built-in ZeroTier stack.
pub async fn perform_port_knock_over_zerotier(
    network_id_str: &str,
    host: &str,
    steps: &[PortKnockStep],
    status_tx: Option<&mpsc::UnboundedSender<SessionEvent>>,
) -> Result<()> {
    if steps.is_empty() {
        return Ok(());
    }
    let net_id = parse_network_id(network_id_str)?;
    let (api, _) = ensure_network_ready(net_id, status_tx).await?;
    let target_ip = resolve_zt_target_ip(host, steps[0].port).await?;

    let summary: String = steps
        .iter()
        .map(|s| format!("{}:{}", s.protocol, s.port))
        .collect::<Vec<_>>()
        .join(" -> ");
    emit_status(
        status_tx,
        format!("Port knocking {target_ip} over ZeroTier ({summary})..."),
    );

    for step in steps {
        let port = step.port;
        let proto = step.protocol;
        let _ = tokio::task::spawn_blocking(move || match proto {
            KnockProtocol::Tcp => {
                // The knock is the connection attempt itself; a socket that did connect is
                // closed when the guard is dropped here.
                let _ = connect_zt_tcp_nonblocking(
                    api,
                    net_id,
                    target_ip,
                    port,
                    Duration::from_millis(500),
                );
            }
            KnockProtocol::Udp => {
                let saddr = ZtsSockAddrBuf::from_ip_port(target_ip, port);
                let (sa_ptr, sa_len) = saddr.as_ptr_and_len();
                let family = saddr.family();
                // SAFETY: plain integer arguments; returns a descriptor or a negative error.
                let fd =
                    api.socket_call(|| unsafe { (api.zts_bsd_socket)(family, ZTS_SOCK_DGRAM, 0) });
                if fd >= 0 {
                    let sock = ZtFdGuard { api, fd };
                    let payload = b"glyph";
                    // SAFETY: `payload` is a live 5-byte buffer and `sa_ptr`/`sa_len` describe
                    // `saddr`, which outlives the call; `fd` is the open socket made above. A
                    // datagram send does not wait for the peer.
                    api.socket_call(|| unsafe {
                        let _ = (api.zts_bsd_sendto)(
                            fd,
                            payload.as_ptr() as *const c_void,
                            payload.len(),
                            0,
                            sa_ptr,
                            sa_len,
                        );
                    });
                    drop(sock);
                }
            }
        })
        .await;

        let delay = step.delay_ms.min(5000);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    }

    Ok(())
}

/// Joins `network_id_str` via Glyph's built-in ZeroTier node and opens an async TCP stream
/// to `host:port` over the virtual ZeroTier tunnel (requiring no OS ZeroTier installation).
pub async fn connect_tcp_stream(
    network_id_str: &str,
    host: &str,
    port: u16,
    status_tx: Option<&mpsc::UnboundedSender<SessionEvent>>,
) -> Result<DuplexStream> {
    let net_id = parse_network_id(network_id_str)?;
    let net_hex = format!("{net_id:016x}");
    let (api, node_hex) = ensure_network_ready(net_id, status_tx).await?;
    let target_ip = resolve_zt_target_ip(host, port).await?;

    emit_status(
        status_tx,
        format!("Connecting to {target_ip}:{port} over ZeroTier ({net_hex})..."),
    );

    // The worker returns a guard, not a bare descriptor: if this future is dropped while the
    // connect is still running, the finished task's result is dropped and the socket closed.
    let sock = tokio::task::spawn_blocking(move || -> Result<ZtFdGuard> {
        match connect_zt_tcp_nonblocking(api, net_id, target_ip, port, Duration::from_secs(20)) {
            Ok(sock) => Ok(sock),
            Err(err) if err == zts_err::EACCES => Err(anyhow!(
                "ZeroTier access denied on network {net_hex}. Authorize Glyph Node ID {node_hex} in ZeroTier Central (https://my.zerotier.com) and retry."
            )),
            Err(err) => {
                let reason = describe_zts_errno(err);
                Err(anyhow!(
                    "ZeroTier connection to {target_ip}:{port} failed: {reason} (errno={err}, network={net_hex}, node={node_hex})"
                ))
            }
        }
    })
    .await
    .context("ZeroTier TCP connect worker panicked")??;

    spawn_zt_duplex_bridge(api, sock)
}

fn spawn_zt_duplex_bridge(api: LibZtApi, sock: ZtFdGuard) -> Result<DuplexStream> {
    let (client_stream, bridge_stream) = tokio::io::duplex(64 * 1024);
    let (mut bridge_reader, mut bridge_writer) = tokio::io::split(bridge_stream);

    let (tx_to_zt, mut rx_from_ssh) = mpsc::channel::<Vec<u8>>(128);
    let (tx_from_zt, mut rx_to_ssh) = mpsc::channel::<Vec<u8>>(128);

    tokio::spawn(async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match bridge_reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx_to_zt.send(buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    tokio::spawn(async move {
        while let Some(chunk) = rx_to_ssh.recv().await {
            if bridge_writer.write_all(&chunk).await.is_err() {
                break;
            }
        }
        let _ = bridge_writer.shutdown().await;
    });

    // The guard moves into the thread. If the thread cannot be started the closure is dropped
    // unrun, which drops the guard and closes the socket, and the caller gets an error instead
    // of a stream that would never carry data.
    std::thread::Builder::new()
        .name("glyph-zt-sock".to_string())
        .spawn(move || {
            // Closed by the guard on every exit from this thread, including a panic.
            let fd = sock.fd;
            let mut tx_in: Option<mpsc::Sender<Vec<u8>>> = Some(tx_from_zt);
            let mut pending_out: Option<(Vec<u8>, usize)> = None;
            let mut ssh_write_eof = false;
            let mut zt_read_eof = false;
            let mut read_buf = vec![0u8; 32 * 1024];

            'pump: loop {
                let mut did_work = false;

                // 1. Drain outbound SSH -> ZeroTier chunks while the socket accepts bytes.
                loop {
                    if pending_out.is_none() && !ssh_write_eof {
                        match rx_from_ssh.try_recv() {
                            Ok(chunk) if !chunk.is_empty() => {
                                pending_out = Some((chunk, 0));
                            }
                            Ok(_) => continue,
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => {
                                ssh_write_eof = true;
                                // SAFETY: `fd` is the open socket this thread owns.
                                api.socket_call(|| unsafe {
                                    let _ = (api.zts_bsd_shutdown)(fd, ZTS_SHUT_WR);
                                });
                                break;
                            }
                        }
                    }

                    let Some((ref chunk, ref mut offset)) = pending_out else {
                        break;
                    };

                    let remaining = &chunk[*offset..];
                    // SAFETY: `remaining` is a live slice for the length passed; the socket is
                    // non-blocking, so the call returns at once and may run under the lock.
                    let (written, errno) = api.socket_call_errno(
                        fd,
                        || unsafe {
                            (api.zts_bsd_write)(
                                fd,
                                remaining.as_ptr() as *const c_void,
                                remaining.len(),
                            )
                        },
                        |n| *n < 0,
                    );

                    if written > 0 {
                        did_work = true;
                        *offset += written as usize;
                        if *offset >= chunk.len() {
                            pending_out = None;
                            continue;
                        }
                    } else if written == 0 {
                        break;
                    } else {
                        if is_would_block_errno(errno) {
                            break;
                        }
                        break 'pump;
                    }
                }

                // 2. Drain inbound ZeroTier -> SSH bytes only when channel capacity is available
                // so lwIP TCP window flow control provides backpressure without blocking writes.
                if !zt_read_eof {
                    if let Some(ref sender) = tx_in {
                        if sender.is_closed() {
                            tx_in = None;
                        } else if sender.capacity() > 0 {
                            // SAFETY: `read_buf` is exclusively borrowed and valid for the
                            // length passed; the socket is non-blocking.
                            let (n, errno) = api.socket_call_errno(
                                fd,
                                || unsafe {
                                    (api.zts_bsd_read)(
                                        fd,
                                        read_buf.as_mut_ptr() as *mut c_void,
                                        read_buf.len(),
                                    )
                                },
                                |n| *n < 0,
                            );
                            if n > 0 {
                                did_work = true;
                                if sender.try_send(read_buf[..n as usize].to_vec()).is_err() {
                                    tx_in = None;
                                }
                            } else if n == 0 {
                                zt_read_eof = true;
                                tx_in = None;
                            } else if !is_would_block_errno(errno) {
                                break 'pump;
                            }
                        }
                    }
                }

                let inbound_done = zt_read_eof || tx_in.is_none();
                let outbound_done = ssh_write_eof && pending_out.is_none();
                if inbound_done && outbound_done {
                    break;
                }

                if !did_work {
                    let mut events: c_short = 0;
                    if !zt_read_eof
                        && tx_in
                            .as_ref()
                            .is_some_and(|s| !s.is_closed() && s.capacity() > 0)
                    {
                        events |= ZTS_POLLIN;
                    }
                    if pending_out.is_some() {
                        events |= ZTS_POLLOUT;
                    }

                    if events != 0 {
                        let mut pfd = ZtsPollFd {
                            fd,
                            events,
                            revents: 0,
                        };
                        // SAFETY: `pfd` is one valid, exclusively borrowed `zts_pollfd` and the
                        // count is 1. Not under the call lock, because it waits.
                        let poll_rc = unsafe { (api.zts_bsd_poll)(&mut pfd, 1, 2) };
                        if poll_rc < 0 {
                            // Only the socket's own error is consulted here: the shared
                            // `zts_errno` may belong to another connection by now. A poll
                            // failure with no socket error is retried; a dead socket shows up
                            // on the next read or write, which is classified under the lock.
                            let errno = api.socket_error_only(fd);
                            if errno != 0 && !is_would_block_errno(errno) {
                                break;
                            }
                            // The failed poll did not wait; do not spin on it.
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        if (pfd.revents & ZTS_POLLNVAL) != 0 {
                            break;
                        }
                        if (pfd.revents & ZTS_POLLERR) != 0 && (pfd.revents & ZTS_POLLIN) == 0 {
                            let errno = api.socket_error_only(fd);
                            if errno != 0 && !is_would_block_errno(errno) {
                                break;
                            }
                        }
                    } else {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }

            // SAFETY: `fd` is still open; the guard closes it straight after.
            api.socket_call(|| unsafe {
                let _ = (api.zts_bsd_shutdown)(fd, ZTS_SHUT_RDWR);
            });
            drop(sock);
        })
        .context("Could not start the ZeroTier connection thread")?;

    Ok(client_stream)
}

/// Generates an offline ZeroTier keypair via `libzt` (`zts_id_new`) to verify that the embedded
/// native runtime loads and executes cleanly without requiring network access.
pub fn self_test_embedded_runtime() -> Result<String> {
    let api = ensure_libzt_loaded()?;
    let mut key_buf = [0 as c_char; ZTS_ID_STR_BUF_LEN];
    let mut key_len = ZTS_ID_STR_BUF_LEN as c_uint;
    // SAFETY: `key_buf` is writable for `key_len` bytes, and `key_len` is a valid in/out
    // pointer telling libzt that capacity.
    let rc = unsafe { (api.zts_id_new)(key_buf.as_mut_ptr(), &mut key_len) };
    if rc != ZTS_ERR_OK {
        return Err(anyhow!("zts_id_new failed with code {rc}"));
    }
    key_buf[ZTS_ID_STR_BUF_LEN - 1] = 0;
    // SAFETY: `key_buf` is a live array that now certainly contains a NUL terminator.
    let id_str = unsafe { CStr::from_ptr(key_buf.as_ptr()) }.to_string_lossy();
    parse_public_identity_node_id(&id_str)
        .ok_or_else(|| anyhow!("zts_id_new returned an unexpected identity format"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_and_rejects_invalid_network_ids() {
        assert_eq!(
            parse_network_id("b9a18a606ff2dd95").unwrap(),
            0xb9a1_8a60_6ff2_dd95
        );
        assert_eq!(
            parse_network_id("  0xB9A18A606FF2DD95 ").unwrap(),
            0xb9a1_8a60_6ff2_dd95
        );
        assert!(parse_network_id("").is_err());
        assert!(parse_network_id("b9a18a606ff2dd9").is_err());
        assert!(parse_network_id("b9a18a606ff2dd955").is_err());
        assert!(parse_network_id("zzzzzzzzzzzzzzzz").is_err());
    }

    #[test]
    fn migrates_legacy_zt_node_without_overwriting_existing() {
        let temp_root =
            std::env::temp_dir().join(format!("glyph-zt-mig-test-{}", uuid::Uuid::new_v4()));
        let legacy = temp_root.join("legacy_zt");
        let target = temp_root.join("v3_zt");

        fs::create_dir_all(legacy.join("networks.d")).unwrap();
        fs::create_dir_all(legacy.join("peers.d")).unwrap();
        fs::write(legacy.join("identity.secret"), b"secret-v2").unwrap();
        fs::write(legacy.join("identity.public"), b"25ac2a1842:0:deadbeef").unwrap();
        fs::write(
            legacy.join("networks.d").join("b9a18a606ff2dd95.conf"),
            b"netconf",
        )
        .unwrap();
        fs::write(legacy.join("peers.d").join("b9a18a606f.peer"), b"peer").unwrap();
        fs::write(legacy.join("roots"), b"stale-roots").unwrap();

        assert!(migrate_zt_node_dir(&legacy, &target).unwrap());
        assert_eq!(
            fs::read(target.join("identity.secret")).unwrap(),
            b"secret-v2"
        );
        assert_eq!(
            parse_public_identity_node_id(
                &fs::read_to_string(target.join("identity.public")).unwrap()
            )
            .as_deref(),
            Some("25ac2a1842")
        );
        assert!(target
            .join("networks.d")
            .join("b9a18a606ff2dd95.conf")
            .is_file());
        assert!(target.join("peers.d").join("b9a18a606f.peer").is_file());
        assert!(!target.join("roots").exists());

        // Subsequent call must never overwrite an existing v3 identity.
        fs::write(legacy.join("identity.secret"), b"different-secret").unwrap();
        assert!(!migrate_zt_node_dir(&legacy, &target).unwrap());
        assert_eq!(
            fs::read(target.join("identity.secret")).unwrap(),
            b"secret-v2"
        );

        let _ = fs::remove_dir_all(&temp_root);
    }

    fn zt_test_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("glyph-zt-{label}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cached_runtime_with_same_length_but_different_bytes_is_rewritten() {
        let dir = zt_test_dir("cache");
        let genuine = b"genuine-libzt-bytes-0123456789".to_vec();

        let path = materialize_embedded_libzt_in(&dir, &genuine).unwrap();
        assert_eq!(fs::read(&path).unwrap(), genuine);

        // Same length, different content: the old size-only check accepted this.
        let mut tampered = genuine.clone();
        tampered[0] ^= 0xff;
        assert_eq!(tampered.len(), genuine.len());
        fs::write(&path, &tampered).unwrap();

        let again = materialize_embedded_libzt_in(&dir, &genuine).unwrap();
        assert_eq!(again, path);
        assert_eq!(fs::read(&again).unwrap(), genuine);

        // A truncated copy is repaired too, and no staging files are left behind.
        fs::write(&path, &genuine[..5]).unwrap();
        materialize_embedded_libzt_in(&dir, &genuine).unwrap();
        assert_eq!(fs::read(&path).unwrap(), genuine);
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn intact_cached_runtime_is_reused_without_rewriting() {
        let dir = zt_test_dir("reuse");
        let genuine = b"another-genuine-libzt".to_vec();
        let path = materialize_embedded_libzt_in(&dir, &genuine).unwrap();
        let first_written = fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(30));
        materialize_embedded_libzt_in(&dir, &genuine).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            first_written
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn libzt_override_must_be_absolute_in_release_builds() {
        assert!(libzt_override_path(None, true).unwrap().is_none());
        assert!(libzt_override_path(Some("   "), true).unwrap().is_none());

        let err = libzt_override_path(Some("libzt.dll"), true).unwrap_err();
        assert!(err.to_string().contains("not an absolute path"));
        assert!(libzt_override_path(Some("./native/libzt.so"), true).is_err());

        let absolute = std::env::temp_dir().join("libzt-test.bin");
        assert!(absolute.is_absolute());
        assert_eq!(
            libzt_override_path(Some(absolute.to_str().unwrap()), true).unwrap(),
            Some(absolute)
        );

        // Development builds keep accepting a relative path.
        assert_eq!(
            libzt_override_path(Some("libzt.dll"), false).unwrap(),
            Some(PathBuf::from("libzt.dll"))
        );
    }

    #[test]
    fn external_library_candidates_are_never_bare_file_names() {
        for candidate in candidate_external_libzt_paths() {
            assert!(
                candidate.is_absolute(),
                "{} would be resolved through the loader search path",
                candidate.display()
            );
        }
    }

    #[test]
    fn startup_resumes_after_a_failed_start_without_repeating_init() {
        use std::cell::Cell;

        let init_calls = Cell::new(0);
        let start_calls = Cell::new(0);
        let mut flags = ZtStartFlags::default();

        // First attempt: init works, start fails (the state the old code lost).
        let first = run_zt_startup_steps(
            &mut flags,
            || {
                init_calls.set(init_calls.get() + 1);
                Ok(())
            },
            || {
                start_calls.set(start_calls.get() + 1);
                Err(anyhow!("start failed"))
            },
        );
        assert!(first.is_err());
        assert_eq!(
            flags,
            ZtStartFlags {
                initialized: true,
                started: false
            }
        );

        // Retry in the same session: init must not run again, start must.
        run_zt_startup_steps(
            &mut flags,
            || {
                init_calls.set(init_calls.get() + 1);
                Ok(())
            },
            || {
                start_calls.set(start_calls.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            flags,
            ZtStartFlags {
                initialized: true,
                started: true
            }
        );
        assert_eq!((init_calls.get(), start_calls.get()), (1, 2));

        // Later attempts (for example after a timeout waiting to come online) call neither.
        run_zt_startup_steps(
            &mut flags,
            || panic!("init must not run on a started node"),
            || panic!("start must not run on a started node"),
        )
        .unwrap();

        // A failed init leaves nothing recorded.
        let mut fresh = ZtStartFlags::default();
        assert!(
            run_zt_startup_steps(&mut fresh, || Err(anyhow!("no storage")), || Ok(())).is_err()
        );
        assert_eq!(fresh, ZtStartFlags::default());
    }

    #[cfg(glyph_embedded_libzt)]
    #[test]
    fn embedded_libzt_loads_and_generates_offline_identity() {
        let node_id = self_test_embedded_runtime().expect("embedded libzt self-test");
        assert_eq!(node_id.len(), 10);
        assert!(node_id.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[tokio::test]
    #[ignore = "requires live GLYPH_LIVE_ZT_NET and GLYPH_LIVE_ZT_HOST"]
    async fn live_zerotier_tcp_banner_probe() {
        let net_id = std::env::var("GLYPH_LIVE_ZT_NET").expect("GLYPH_LIVE_ZT_NET");
        let host = std::env::var("GLYPH_LIVE_ZT_HOST").expect("GLYPH_LIVE_ZT_HOST");
        let port: u16 = std::env::var("GLYPH_LIVE_ZT_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(22);

        let (tx, mut rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(SessionEvent::Status(msg)) = rx.recv().await {
                println!("[ZT STATUS] {msg}");
            }
        });

        let mut stream = connect_tcp_stream(&net_id, &host, port, Some(&tx))
            .await
            .expect("live ZeroTier TCP connect");

        let mut banner = [0u8; 128];
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut banner))
            .await
            .expect("SSH banner read timeout")
            .expect("SSH banner read error");
        let text = String::from_utf8_lossy(&banner[..n]);
        println!("[ZT BANNER] {}", text.trim());
        assert!(
            text.starts_with("SSH-"),
            "Expected SSH greeting banner, received: {text:?}"
        );

        if std::env::var_os("GLYPH_LIVE_ZT_ECHO").is_some() {
            let payload = b"GLYPH_ZEROTIER_FULL_DUPLEX_OK\n";
            stream.write_all(payload).await.expect("ZT stream write");
            let mut echo_buf = vec![0u8; payload.len()];
            tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut echo_buf))
                .await
                .expect("ZT echo timeout")
                .expect("ZT echo read");
            assert_eq!(&echo_buf[..], payload);
            println!("[ZT ECHO] Bidirectional payload verified!");
        }
    }
}

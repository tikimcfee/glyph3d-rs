//! Combined XDG Desktop Portal (`RemoteDesktop` v2 + `ScreenCast` v6) session manager for Linux
//! Wayland (`kwin_wayland` / `xdg-desktop-portal-kde`).
//!
//! Key XDG Portal invariants:
//! - Combined ScreenCast + RemoteDesktop sessions are created via `RemoteDesktop.CreateSession`,
//!   then configured via `RemoteDesktop.SelectDevices` + `ScreenCast.SelectSources`, then started
//!   via `RemoteDesktop.Start`.
//! - Persistence (`persist_mode = 2` + `restore_token`) is passed **exclusively** to
//!   `RemoteDesktop.SelectDevices` (never to `ScreenCast.SelectSources` on a combined session).
//! - Restore tokens are single-use: every successful `Start` returns a fresh `restore_token`
//!   which is atomically persisted (`0600`) before streaming begins. `SelectDevices` spends the
//!   old one, so from there setup runs on to the save even if the viewer has gone
//!   ([`negotiate_session`]), and sessions sharing a token file take turns ([`wait_for_turn`]).
//! - Signal match rules on `/org/freedesktop/portal/desktop/request/{sender}/{token}` are
//!   subscribed **before** calling each portal method so instant silent restores never race.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type as MessageType;
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedObjectPath, OwnedValue, Value};
use zbus::MatchRule;

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const IFACE_REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
const IFACE_SCREEN_CAST: &str = "org.freedesktop.portal.ScreenCast";
const IFACE_REQUEST: &str = "org.freedesktop.portal.Request";
const IFACE_SESSION: &str = "org.freedesktop.portal.Session";

/// `RemoteDesktop` device bitmask: `1 = KEYBOARD`, `2 = POINTER`, `4 = TOUCHSCREEN`.
const DEVICE_TYPES_ALL: u32 = 1 | 2 | 4;
/// `ScreenCast` source bitmask: `1 = MONITOR`, `4 = VIRTUAL`.
const SOURCE_TYPE_MONITOR: u32 = 1;
const SOURCE_TYPE_VIRTUAL: u32 = 4;
/// `ScreenCast` cursor mode: `2 = Embedded` (snapshots), `4 = Metadata` (Phase 2 hardware cursor).
const CURSOR_MODE_EMBEDDED: u32 = 2;
const CURSOR_MODE_METADATA: u32 = 4;
/// `persist_mode = 2`: persist permission grant until explicitly revoked by the user.
const PERSIST_MODE_REVOKED: u32 = 2;

static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

/// Metadata for the granted PipeWire ScreenCast stream.
#[derive(Clone, Debug)]
pub struct PortalStreamInfo {
    pub node_id: u32,
    pub width: u32,
    pub height: u32,
    pub position: Option<(i32, i32)>,
    pub mapping_id: Option<String>,
}

/// Active combined KDE Wayland portal session (closes cleanly on `Drop`).
pub struct PortalSession {
    conn: Connection,
    session_path: OwnedObjectPath,
    pub streams: Vec<PortalStreamInfo>,
    pipewire_fd: Option<OwnedFd>,
    eis_fd: Option<OwnedFd>,
}

impl PortalSession {
    pub fn take_pipewire_fd(&mut self) -> Option<OwnedFd> {
        self.pipewire_fd.take()
    }

    pub fn take_eis_fd(&mut self) -> Option<OwnedFd> {
        self.eis_fd.take()
    }
}

impl Drop for PortalSession {
    fn drop(&mut self) {
        let _ = self.conn.call_method(
            Some(PORTAL_DEST),
            self.session_path.as_ref(),
            Some(IFACE_SESSION),
            "Close",
            &(),
        );
    }
}

#[derive(Serialize, Deserialize)]
struct SavedToken {
    restore_token: String,
}

fn token_file_path(virtual_output: bool) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let name = if virtual_output {
        "portal-token-virtual.json"
    } else {
        "portal-token-monitors.json"
    };
    Some(PathBuf::from(home).join(".local/share/g3d-desk").join(name))
}

/// Remove saved portal restore tokens so the next connection re-opens the OS monitor picker.
///
/// # Errors
/// Returns an error if removing an existing token file fails.
pub fn reset_saved_tokens() -> Result<Vec<PathBuf>, String> {
    let Some(home) = std::env::var_os("HOME") else {
        return Ok(Vec::new());
    };
    let dir = PathBuf::from(home).join(".local/share/g3d-desk");
    let mut removed = Vec::new();
    for name in [
        "portal-token-screen.json",
        "portal-token-monitors.json",
        "portal-token-virtual.json",
    ] {
        let p = dir.join(name);
        if p.exists() {
            fs::remove_file(&p).map_err(|e| format!("remove {}: {e}", p.display()))?;
            removed.push(p);
        }
    }
    Ok(removed)
}

fn load_restore_token(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let saved: SavedToken = serde_json::from_str(&raw).ok()?;
    let trimmed = saved.restore_token.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn save_restore_token(path: &Path, token: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        local_sock::ensure_private_dir(parent, "g3d-desk portal token dir")?;
    }
    let json = serde_json::to_vec(&SavedToken {
        restore_token: token.to_owned(),
    })
    .map_err(|e| format!("serialize token: {e}"))?;
    local_sock::write_atomic(path, &json)
        .map_err(|e| format!("write token {}: {e}", path.display()))
}

/// The lock file sessions sharing the token at `path` take turns on.
fn open_token_lock(path: &Path) -> Result<File, String> {
    if let Some(parent) = path.parent() {
        local_sock::ensure_private_dir(parent, "g3d-desk portal token dir")?;
    }
    let lock_path = path.with_extension("lock");
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .map_err(|e| format!("open token lock {}: {e}", lock_path.display()))
}

/// Wait for this process's turn on a single-use token, held until the returned file drops (the
/// kernel drops it if the process dies). Two sessions reading one token would leave the second
/// facing an approval prompt.
fn wait_for_turn(
    lock: File,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<File, String> {
    let (tx, rx) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("g3d-portal-turn".to_owned())
        .spawn(move || {
            let res = lock.lock().map(|()| lock);
            let _ = tx.send(res.map_err(|e| format!("lock portal token: {e}")));
        })
        .map_err(|e| format!("spawn portal token waiter: {e}"))?;
    recv_or_cancel(&rx, "portal token turn", timeout, cancel)
}

/// Replace the saved token after a session spent it: with its successor, or with nothing, so the
/// next session waits the full approval time instead of offering a dead token.
fn store_token(path: &Path, successor: Option<&str>) {
    let res = match successor {
        Some(tok) => save_restore_token(path, tok),
        None => fs::remove_file(path).map_err(|e| format!("remove {}: {e}", path.display())),
    };
    match (res, successor) {
        (Ok(()), Some(_)) => log::info!("g3d-desk: persisted rotated portal restore_token"),
        (Ok(()), None) => log::warn!(
            "g3d-desk: portal restore_token was spent without a replacement; \
             the next session needs approval on this host's screen"
        ),
        (Err(err), _) => log::warn!("g3d-desk: failed updating portal restore_token: {err}"),
    }
}

/// Print read-only portal versions and restore-token status for `g3d-desk probe`.
pub fn probe_portal_summary() {
    match Connection::session() {
        Ok(conn) => {
            let sc_ver = query_u32_prop(&conn, IFACE_SCREEN_CAST, "version");
            let sc_src = query_u32_prop(&conn, IFACE_SCREEN_CAST, "AvailableSourceTypes");
            let rd_ver = query_u32_prop(&conn, IFACE_REMOTE_DESKTOP, "version");
            let rd_dev = query_u32_prop(&conn, IFACE_REMOTE_DESKTOP, "AvailableDeviceTypes");
            println!(
                "portal: ScreenCast=v{} (sources=0x{:x}) RemoteDesktop=v{} (devices=0x{:x})",
                sc_ver.unwrap_or(0),
                sc_src.unwrap_or(0),
                rd_ver.unwrap_or(0),
                rd_dev.unwrap_or(0),
            );
        }
        Err(err) => {
            println!("portal: unavailable ({err})");
        }
    }
    for (label, virt) in [("monitors", false), ("virtual", true)] {
        if let Some(p) = token_file_path(virt) {
            let present = load_restore_token(&p).is_some();
            println!("restore_token[{label}]: {} (saved={present})", p.display());
        }
    }
}

fn query_u32_prop(conn: &Connection, iface: &str, prop: &str) -> Option<u32> {
    let reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(iface, prop),
        )
        .ok()?;
    let val: OwnedValue = reply.body().deserialize().ok()?;
    u32::try_from(val).ok()
}

/// Open a combined `RemoteDesktop` + `ScreenCast` portal session (or video-only when
/// `with_input == false` for one-shot snapshots), honoring an optional viewer-disconnect `cancel`
/// flag and strict wall-clock timeouts so workers never hang holding VRAM (D5).
///
/// # Errors
/// Returns an error if DBus, the portal, timeout, disconnect, or the user refuses the session.
pub fn open_portal_session(
    virtual_output: bool,
    with_input: bool,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<PortalSession, String> {
    /// As long as one session can hold the token: three 10 s requests and a 60 s prompt.
    const TURN_TIMEOUT: Duration = Duration::from_secs(90);
    // A portal that stops answering must not hold the token's turn for good.
    let conn = zbus::blocking::connection::Builder::session()
        .map(|b| b.method_timeout(Duration::from_secs(10)))
        .and_then(zbus::blocking::connection::Builder::build)
        .map_err(|e| format!("connect D-Bus session bus: {e}"))?;
    let token_path = token_file_path(virtual_output);
    let mut turn = match token_path.as_deref().map(open_token_lock) {
        Some(Ok(lock)) => Some(wait_for_turn(lock, TURN_TIMEOUT, cancel.as_deref())?),
        Some(Err(err)) => {
            log::warn!("g3d-desk: sharing the portal token without taking turns: {err}");
            None
        }
        None => None,
    };
    let saved_token = token_path.as_deref().and_then(load_restore_token);
    if !with_input && saved_token.is_none() {
        // A snapshot without a token neither spends nor saves one.
        turn = None;
    }
    let _turn = turn;

    if with_input {
        open_combined_session(
            conn,
            virtual_output,
            token_path.as_deref(),
            saved_token.as_deref(),
            cancel.as_deref(),
        )
    } else {
        open_screencast_only_session(
            conn,
            virtual_output,
            saved_token.as_deref(),
            cancel.as_deref(),
        )
    }
}

type PortalResults = HashMap<String, OwnedValue>;

/// The portal requests that set up a combined session, in the order they are made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SetupStep {
    CreateSession,
    /// Hands over the saved restore token, which spends it.
    SelectDevices,
    SelectSources,
    /// Returns the token's successor.
    Start,
}

/// Make the setup requests in order and return `Start`'s results.
///
/// A viewer hanging up (`cancel`) ends setup at once, except between spending `saved_token` and
/// storing its successor: abandoning that stretch would lose the host's standing approval, and
/// every later session would wait on a prompt nobody is there to answer. The requests' own
/// timeouts still bound it.
fn negotiate_session(
    has_saved_token: bool,
    cancel: Option<&AtomicBool>,
    mut request: impl FnMut(SetupStep, Option<&AtomicBool>) -> Result<PortalResults, String>,
    mut store_token: impl FnMut(Option<&str>),
) -> Result<PortalResults, String> {
    let still_wanted = || match cancel {
        Some(c) if c.load(Ordering::Acquire) => {
            Err("portal setup aborted: viewer disconnected".to_owned())
        }
        _ => Ok(()),
    };
    still_wanted()?;
    request(SetupStep::CreateSession, cancel)?;
    still_wanted()?;

    let cancel_setup = if has_saved_token { None } else { cancel };
    // A failure here may have come before the portal took the token, so the token stays: if it
    // is dead after all, the next session's `Start` finds out and forgets it.
    request(SetupStep::SelectDevices, cancel_setup)?;
    let started = request(SetupStep::SelectSources, cancel_setup)
        .and_then(|_| request(SetupStep::Start, cancel_setup));
    let successor = started
        .as_ref()
        .ok()
        .and_then(|res| extract_string(res, "restore_token"));
    if has_saved_token || successor.is_some() {
        store_token(successor.as_deref());
    }
    let results = started?;
    still_wanted()?;
    Ok(results)
}

fn open_combined_session(
    conn: Connection,
    virtual_output: bool,
    token_path: Option<&Path>,
    saved_token: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<PortalSession, String> {
    const SETUP_TIMEOUT: Duration = Duration::from_secs(10);
    let start_timeout = if saved_token.is_some() {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(60)
    };
    let mut session_path: Option<OwnedObjectPath> = None;
    let start_res = negotiate_session(
        saved_token.is_some(),
        cancel,
        |step, cancel| {
            let handle_token = next_token("req");
            let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
            opts.insert("handle_token", Value::from(handle_token.as_str()));
            if step == SetupStep::CreateSession {
                let session_token = next_token("g3ddesk_sess");
                opts.insert("session_handle_token", Value::from(session_token.as_str()));
                let res = portal_call_and_wait(
                    &conn,
                    IFACE_REMOTE_DESKTOP,
                    "CreateSession",
                    &handle_token,
                    &(opts,),
                    SETUP_TIMEOUT,
                    cancel,
                )?;
                let handle = extract_string(&res, "session_handle").ok_or_else(|| {
                    "RemoteDesktop.CreateSession did not return session_handle".to_owned()
                })?;
                session_path = Some(
                    OwnedObjectPath::try_from(handle)
                        .map_err(|e| format!("invalid session_handle path: {e}"))?,
                );
                return Ok(res);
            }
            let session = session_path
                .as_ref()
                .ok_or_else(|| format!("portal {step:?} before CreateSession"))?
                .as_ref();
            match step {
                SetupStep::CreateSession => unreachable!("returned above"),
                SetupStep::SelectDevices => {
                    // Holds persist_mode & restore_token for the combined session!
                    opts.insert("types", Value::from(DEVICE_TYPES_ALL));
                    opts.insert("persist_mode", Value::from(PERSIST_MODE_REVOKED));
                    if let Some(tok) = saved_token {
                        opts.insert("restore_token", Value::from(tok));
                    }
                    portal_call_and_wait(
                        &conn,
                        IFACE_REMOTE_DESKTOP,
                        "SelectDevices",
                        &handle_token,
                        &(session, opts),
                        SETUP_TIMEOUT,
                        cancel,
                    )
                }
                SetupStep::SelectSources => {
                    // NO persist_mode/restore_token on combined sessions per spec!
                    let source_type = if virtual_output {
                        SOURCE_TYPE_VIRTUAL
                    } else {
                        SOURCE_TYPE_MONITOR
                    };
                    opts.insert("types", Value::from(source_type));
                    opts.insert("multiple", Value::from(!virtual_output));
                    opts.insert("cursor_mode", Value::from(CURSOR_MODE_METADATA));
                    portal_call_and_wait(
                        &conn,
                        IFACE_SCREEN_CAST,
                        "SelectSources",
                        &handle_token,
                        &(session, opts),
                        SETUP_TIMEOUT,
                        cancel,
                    )
                }
                // Restores silently when the token is valid; prompts once otherwise.
                SetupStep::Start => portal_call_and_wait(
                    &conn,
                    IFACE_REMOTE_DESKTOP,
                    "Start",
                    &handle_token,
                    &(session, "", opts),
                    start_timeout,
                    cancel,
                ),
            }
        },
        |successor| {
            if let Some(path) = token_path {
                store_token(path, successor);
            }
        },
    )?;
    let session_path =
        session_path.ok_or_else(|| "portal setup finished without a session".to_owned())?;

    let streams = parse_all_streams(&start_res)?;

    // 5. ScreenCast.OpenPipeWireRemote -> OwnedFd
    let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
    let pw_reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(IFACE_SCREEN_CAST),
            "OpenPipeWireRemote",
            &(session_path.as_ref(), &empty_opts),
        )
        .map_err(|e| format!("ScreenCast.OpenPipeWireRemote failed: {e}"))?;
    let pw_zfd: ZOwnedFd = pw_reply
        .body()
        .deserialize()
        .map_err(|e| format!("decode PipeWire FD: {e}"))?;
    let pipewire_fd: OwnedFd = pw_zfd.into();

    // 6. RemoteDesktop.ConnectToEIS -> OwnedFd
    let eis_fd = match conn.call_method(
        Some(PORTAL_DEST),
        PORTAL_PATH,
        Some(IFACE_REMOTE_DESKTOP),
        "ConnectToEIS",
        &(session_path.as_ref(), &empty_opts),
    ) {
        Ok(reply) => match reply.body().deserialize::<ZOwnedFd>() {
            Ok(zfd) => Some(OwnedFd::from(zfd)),
            Err(err) => {
                log::warn!("g3d-desk: decode ConnectToEIS FD failed: {err}");
                None
            }
        },
        Err(err) => {
            log::warn!("g3d-desk: RemoteDesktop.ConnectToEIS failed (view-only mode): {err}");
            None
        }
    };

    Ok(PortalSession {
        conn,
        session_path,
        streams,
        pipewire_fd: Some(pipewire_fd),
        eis_fd,
    })
}

fn open_screencast_only_session(
    conn: Connection,
    virtual_output: bool,
    saved_token: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<PortalSession, String> {
    if saved_token.is_some() {
        let token_path = token_file_path(virtual_output);
        return open_combined_session(
            conn,
            virtual_output,
            token_path.as_deref(),
            saved_token,
            cancel,
        );
    }

    const TIMEOUT: Duration = Duration::from_secs(30);
    let session_token = next_token("g3ddesk_snap");
    let create_res = {
        let handle_token = next_token("req");
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("handle_token", Value::from(handle_token.as_str()));
        opts.insert("session_handle_token", Value::from(session_token.as_str()));
        portal_call_and_wait(
            &conn,
            IFACE_SCREEN_CAST,
            "CreateSession",
            &handle_token,
            &(opts,),
            Duration::from_secs(10),
            cancel,
        )?
    };
    let session_handle_str: String = extract_string(&create_res, "session_handle")
        .ok_or_else(|| "ScreenCast.CreateSession did not return session_handle".to_owned())?;
    let session_path = OwnedObjectPath::try_from(session_handle_str)
        .map_err(|e| format!("invalid session_handle path: {e}"))?;

    let source_type = if virtual_output {
        SOURCE_TYPE_VIRTUAL
    } else {
        SOURCE_TYPE_MONITOR
    };
    {
        let handle_token = next_token("req");
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("handle_token", Value::from(handle_token.as_str()));
        opts.insert("types", Value::from(source_type));
        opts.insert("multiple", Value::from(false));
        opts.insert("cursor_mode", Value::from(CURSOR_MODE_EMBEDDED));
        opts.insert("persist_mode", Value::from(PERSIST_MODE_REVOKED));
        let _ = portal_call_and_wait(
            &conn,
            IFACE_SCREEN_CAST,
            "SelectSources",
            &handle_token,
            &(session_path.as_ref(), opts),
            Duration::from_secs(10),
            cancel,
        )?;
    }

    let start_res = {
        let handle_token = next_token("req");
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("handle_token", Value::from(handle_token.as_str()));
        portal_call_and_wait(
            &conn,
            IFACE_SCREEN_CAST,
            "Start",
            &handle_token,
            &(session_path.as_ref(), "", opts),
            TIMEOUT,
            cancel,
        )?
    };
    let streams = parse_all_streams(&start_res)?;

    let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
    let pw_reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(IFACE_SCREEN_CAST),
            "OpenPipeWireRemote",
            &(session_path.as_ref(), &empty_opts),
        )
        .map_err(|e| format!("ScreenCast.OpenPipeWireRemote failed: {e}"))?;
    let pw_zfd: ZOwnedFd = pw_reply
        .body()
        .deserialize()
        .map_err(|e| format!("decode PipeWire FD: {e}"))?;

    Ok(PortalSession {
        conn,
        session_path,
        streams,
        pipewire_fd: Some(pw_zfd.into()),
        eis_fd: None,
    })
}

fn next_token(prefix: &str) -> String {
    let seq = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{seq}", std::process::id())
}

fn portal_call_and_wait<B>(
    conn: &Connection,
    iface: &str,
    method: &str,
    handle_token: &str,
    body: &B,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<HashMap<String, OwnedValue>, String>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    let unique = conn
        .unique_name()
        .ok_or_else(|| "D-Bus connection missing unique_name".to_owned())?;
    let sender_part = unique.as_str().trim_start_matches(':').replace('.', "_");
    let req_path = format!("/org/freedesktop/portal/desktop/request/{sender_part}/{handle_token}");

    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface(IFACE_REQUEST)
        .map_err(|e| format!("match rule iface: {e}"))?
        .member("Response")
        .map_err(|e| format!("match rule member: {e}"))?
        .path(req_path.as_str())
        .map_err(|e| format!("match rule path: {e}"))?
        .build();

    // Subscribe BEFORE issuing the D-Bus method call so fast silent restores never race!
    let mut signals = MessageIterator::for_match_rule(rule, conn, None)
        .map_err(|e| format!("subscribe portal Response for {method}: {e}"))?;

    let _reply = conn
        .call_method(Some(PORTAL_DEST), PORTAL_PATH, Some(iface), method, body)
        .map_err(|e| format!("{iface}.{method} D-Bus call failed: {e}"))?;

    // Receive Response on a helper thread so we can enforce `timeout` and viewer disconnect
    // cancellation cleanly (D5: prevents unattended portal dialogs from wedging workers forever).
    let iface_s = iface.to_owned();
    let method_s = method.to_owned();
    let (tx, rx) = mpsc::sync_channel::<Result<HashMap<String, OwnedValue>, String>>(1);
    let _ = thread::Builder::new()
        .name(format!("g3d-portal-{method}"))
        .spawn(move || {
            let res = if let Some(msg_res) = signals.next() {
                msg_res
                    .map_err(|e| format!("{iface_s}.{method_s} signal read failed: {e}"))
                    .and_then(|msg| {
                        let (code, results): (u32, HashMap<String, OwnedValue>) = msg
                            .body()
                            .deserialize()
                            .map_err(|e| format!("decode {iface_s}.{method_s} Response: {e}"))?;
                        if code != 0 {
                            let reason = match code {
                                1 => "cancelled by user",
                                _ => "portal rejected or failed",
                            };
                            Err(format!(
                                "{iface_s}.{method_s} failed (code={code}: {reason})"
                            ))
                        } else {
                            Ok(results)
                        }
                    })
            } else {
                Err(format!(
                    "{iface_s}.{method_s} closed without Response signal"
                ))
            };
            let _ = tx.send(res);
        });

    recv_or_cancel(&rx, &format!("{iface}.{method}"), timeout, cancel)
}

/// Wait for a helper thread's one result, giving up at `timeout` or when the viewer leaves.
fn recv_or_cancel<T>(
    rx: &mpsc::Receiver<Result<T, String>>,
    what: &str,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<T, String> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(format!("{what} aborted: viewer disconnected"));
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return Err(format!("{what} timed out after {}s", timeout.as_secs()));
        };
        let slice = rem.min(Duration::from_millis(200));
        match rx.recv_timeout(slice) {
            Ok(res) => return res,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(format!("{what} wait thread terminated"));
            }
        }
    }
}

fn extract_string(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let val = map.get(key)?;
    String::try_from(val.clone()).ok()
}

fn parse_all_streams(
    results: &HashMap<String, OwnedValue>,
) -> Result<Vec<PortalStreamInfo>, String> {
    let streams_val = results
        .get("streams")
        .ok_or_else(|| "portal Start Response contained no 'streams' entry".to_owned())?;
    let streams: Vec<(u32, HashMap<String, OwnedValue>)> = streams_val
        .clone()
        .try_into()
        .map_err(|e| format!("decode portal 'streams' array: {e}"))?;
    if streams.is_empty() {
        return Err("portal Start Response returned 0 streams".to_owned());
    }

    let mut parsed: Vec<PortalStreamInfo> = streams
        .into_iter()
        .map(|(node_id, props)| {
            let (w, h) = props
                .get("size")
                .and_then(|v| <(i32, i32)>::try_from(v.clone()).ok())
                .map_or((1920, 1080), |(w, h)| (w.max(2) as u32, h.max(2) as u32));
            let position = props
                .get("position")
                .and_then(|v| <(i32, i32)>::try_from(v.clone()).ok());
            let mapping_id = extract_string(&props, "mapping_id");
            PortalStreamInfo {
                node_id,
                width: w,
                height: h,
                position,
                mapping_id,
            }
        })
        .collect();

    // Deterministic left-to-right, top-to-bottom ordering so Monitor 1 is always the leftmost display.
    parsed.sort_by_key(|s| (s.position.unwrap_or((0, 0)), s.node_id));
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// The portal's token rule and nothing else: `SelectDevices` spends the token it is given,
    /// and only a `Start` that is waited for hands back the next one.
    struct FakePortal {
        valid: Option<String>,
        saved: Option<String>,
        /// `SelectDevices` fails before it looks at the token.
        broken: bool,
        steps: Vec<SetupStep>,
    }

    /// Run one session against `portal`; the viewer hangs up while `hangup_at` is being served.
    fn session(
        portal: &RefCell<FakePortal>,
        hangup_at: Option<SetupStep>,
    ) -> Result<PortalResults, String> {
        let gone = AtomicBool::new(false);
        let offered = portal.borrow().saved.clone();
        let mut restored = false;
        negotiate_session(
            offered.is_some(),
            Some(&gone),
            |step, cancel| {
                let mut p = portal.borrow_mut();
                p.steps.push(step);
                if step == SetupStep::SelectDevices {
                    if p.broken {
                        return Err("Invalid session".to_owned());
                    }
                    restored = p.valid.take() == offered;
                }
                if hangup_at == Some(step) {
                    gone.store(true, Ordering::Release);
                }
                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Err(format!("{step:?} aborted: viewer disconnected"));
                }
                if step == SetupStep::Start && !restored {
                    return Err("the host would be prompting".to_owned());
                }
                let mut res = PortalResults::new();
                if step == SetupStep::Start {
                    let next = format!("tok{}", p.steps.len());
                    p.valid = Some(next.clone());
                    let val = OwnedValue::try_from(Value::from(next)).expect("string value");
                    res.insert("restore_token".to_owned(), val);
                }
                Ok(res)
            },
            |successor| portal.borrow_mut().saved = successor.map(str::to_owned),
        )
    }

    fn portal(token: Option<&str>) -> RefCell<FakePortal> {
        RefCell::new(FakePortal {
            valid: token.map(str::to_owned),
            saved: token.map(str::to_owned),
            broken: false,
            steps: Vec::new(),
        })
    }

    #[test]
    fn a_viewer_leaving_at_any_step_never_costs_the_saved_token() {
        for step in [
            SetupStep::CreateSession,
            SetupStep::SelectDevices,
            SetupStep::SelectSources,
            SetupStep::Start,
        ] {
            let p = portal(Some("tok0"));
            let err = session(&p, Some(step)).expect_err("nobody is watching any more");
            assert!(err.contains("viewer disconnected"), "{step:?}: {err}");
            {
                let p = p.borrow();
                assert!(p.saved.is_some(), "{step:?} lost the standing approval");
                assert_eq!(p.saved, p.valid, "{step:?} left a dead token behind");
            }
            session(&p, None).unwrap_or_else(|e| panic!("next session after {step:?}: {e}"));
        }
    }

    #[test]
    fn a_viewer_leaving_an_unapproved_prompt_ends_it_at_once() {
        let p = portal(None);
        session(&p, Some(SetupStep::SelectDevices)).expect_err("viewer left");
        assert_eq!(
            p.borrow().steps,
            [SetupStep::CreateSession, SetupStep::SelectDevices]
        );
    }

    #[test]
    fn a_token_the_portal_no_longer_honours_is_forgotten() {
        let p = portal(Some("tok0"));
        p.borrow_mut().valid = Some("someone else's".to_owned());
        session(&p, None).expect_err("prompt unanswered");
        assert_eq!(p.borrow().saved, None);
    }

    #[test]
    fn a_portal_that_fails_before_taking_the_token_leaves_it_saved() {
        let p = portal(Some("tok0"));
        p.borrow_mut().broken = true;
        session(&p, None).expect_err("SelectDevices refused");
        p.borrow_mut().broken = false;
        session(&p, None).expect("the approval still stands");
    }

    #[test]
    fn sessions_take_turns_on_one_token_and_a_departed_viewer_stops_waiting() {
        let dir = std::env::temp_dir().join(format!("g3d-desk-turn-{}", std::process::id()));
        let path = dir.join("portal-token-test.json");
        let long = Duration::from_secs(30);
        let lock = || open_token_lock(&path).expect("open lock file");
        let turn = wait_for_turn(lock(), long, None).expect("first session's turn");

        let err = wait_for_turn(lock(), Duration::ZERO, None).expect_err("must wait");
        assert!(err.contains("timed out"), "{err}");
        let gone = AtomicBool::new(true);
        let err = wait_for_turn(lock(), long, Some(&gone)).expect_err("viewer left");
        assert!(err.contains("viewer disconnected"), "{err}");

        drop(turn);
        wait_for_turn(lock(), long, None).expect("its turn once the first is done");
        let _ = fs::remove_dir_all(&dir);
    }
}

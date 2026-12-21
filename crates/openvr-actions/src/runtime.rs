use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Mutex, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use libloading::Library;
use openvr_overlay::ClientGuard;

use crate::{ActionManifest, DigitalActionState, OpenVrBackend, StepOutcome, VrEvent};

const VR_APPLICATION_BACKGROUND: c_int = 3;
const VR_APPLICATION_UTILITY: c_int = 4;
const VR_INIT_ERROR_NONE: c_int = 0;
const VR_INIT_ERROR_INIT_RETRY: c_int = 115;
const VR_INIT_ERROR_DRIVER_WIRELESS_HMD_NOT_CONNECTED: c_int = 213;
const VR_INPUT_ERROR_NONE: c_int = 0;
const VR_INPUT_ERROR_IPC_ERROR: c_int = 7;
const VR_EVENT_QUIT: u32 = 700;
const INVALID_HANDLE: u64 = 0;

// IVRSystem_023 inserted PollNextEventWithPoseAndOverlays before AcknowledgeQuit_Exiting.
const IVR_SYSTEM_FN_TABLES: [(&[u8], usize); 2] = [
    (b"FnTable:IVRSystem_023\0", 44),
    (b"FnTable:IVRSystem_022\0", 43),
];
const IVR_INPUT_FN_TABLE: &[u8] = b"FnTable:IVRInput_010\0";
const IVR_APPLICATIONS_FN_TABLE: &[u8] = b"FnTable:IVRApplications_007\0";
const VR_APPLICATION_ERROR_NONE: c_int = 0;
const VR_APPLICATION_ERROR_APP_KEY_ALREADY_EXISTS: c_int = 100;
const VR_APPLICATION_ERROR_UNKNOWN_APPLICATION: c_int = 104;
const IVR_APPLICATIONS_ADD_MANIFEST_SLOT: usize = 0;
const IVR_APPLICATIONS_IDENTIFY_SLOT: usize = 11;
const IVR_APPLICATIONS_SET_AUTO_LAUNCH_SLOT: usize = 17;

type VrInitInternalFn = unsafe extern "C" fn(*mut c_int, c_int) -> u32;
type VrShutdownInternalFn = unsafe extern "C" fn();
type VrGetGenericInterfaceFn = unsafe extern "C" fn(*const c_char, *mut c_int) -> *mut c_void;
type VrGetInitErrorSymbolFn = unsafe extern "C" fn(c_int) -> *const c_char;
type AddApplicationManifestFn = unsafe extern "system" fn(*const c_char, bool) -> c_int;
type IdentifyApplicationFn = unsafe extern "system" fn(u32, *const c_char) -> c_int;
type SetApplicationAutoLaunchFn = unsafe extern "system" fn(*const c_char, bool) -> c_int;

// OpenVR C API `VREvent_t` (`openvr_capi.h`: `#pragma pack(push, 4)` on Linux/macOS -> 60 bytes;
// default 8-byte union alignment on Windows -> 64 bytes with `data` at offset 16).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[repr(C, packed(4))]
struct VrEventRaw {
    event_type: u32,
    tracked_device_index: u32,
    event_age_seconds: f32,
    data: [u64; 6],
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[repr(C)]
struct VrEventRaw {
    event_type: u32,
    tracked_device_index: u32,
    event_age_seconds: f32,
    data: [u64; 6],
}

#[repr(C)]
struct VrActiveActionSetRaw {
    action_set: u64,
    restricted_to_device: u64,
    secondary_action_set: u64,
    padding: u32,
    priority: i32,
}

#[repr(C)]
struct InputDigitalActionDataRaw {
    active: bool,
    _pad0: [u8; 7],
    active_origin: u64,
    state: bool,
    changed: bool,
    _pad1: [u8; 2],
    update_time: f32,
}

// `FnTable:IVRInput_010` prefix matching `openvr_capi.h`.
#[repr(C)]
struct VrInputFnTable {
    set_action_manifest_path: unsafe extern "system" fn(*const c_char) -> c_int,
    get_action_set_handle: unsafe extern "system" fn(*const c_char, *mut u64) -> c_int,
    get_action_handle: unsafe extern "system" fn(*const c_char, *mut u64) -> c_int,
    get_input_source_handle: *const c_void,
    update_action_state: unsafe extern "system" fn(*mut VrActiveActionSetRaw, u32, u32) -> c_int,
    get_digital_action_data:
        unsafe extern "system" fn(u64, *mut InputDigitalActionDataRaw, u32, u64) -> c_int,
}

// `PollNextEvent` is at slot 29 in `VR_IVRSystem_FnTable` (`IVRSystem_022` and `IVRSystem_023`).
const IVR_SYSTEM_POLL_NEXT_EVENT_SLOT: usize = 29;
type PollNextEventFn = unsafe extern "system" fn(*mut VrEventRaw, u32) -> bool;
type AcknowledgeQuitFn = unsafe extern "system" fn();

const AUTO_LAUNCH_TIMEOUT: Duration = Duration::from_secs(2);
const TIMEOUT_ERROR: &str = "OpenVR auto-launch request timed out";
const BUSY_ERROR: &str = "OpenVR session busy";

enum Slot {
    Idle,
    Background(SyncSender<AutoLaunch>),
    Utility,
}

static RUNTIME: Mutex<Slot> = Mutex::new(Slot::Idle);

struct Owner<'a>(&'a Mutex<Slot>);

impl Drop for Owner<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|err| err.into_inner()) = Slot::Idle;
    }
}

fn reserve_background<'a>(
    runtime: &'a Mutex<Slot>,
    stop: &AtomicBool,
) -> Result<(Owner<'a>, Receiver<AutoLaunch>), String> {
    let deadline = Instant::now() + AUTO_LAUNCH_TIMEOUT;
    loop {
        check_stop(stop)?;
        {
            let mut slot = runtime.lock().unwrap_or_else(|err| err.into_inner());
            match *slot {
                Slot::Idle => {
                    let (tx, rx) = mpsc::sync_channel(1);
                    *slot = Slot::Background(tx);
                    return Ok((Owner(runtime), rx));
                }
                Slot::Background(_) => {
                    return Err("OpenVR background session already active".into());
                }
                Slot::Utility => {}
            }
        }
        if Instant::now() >= deadline {
            return Err(BUSY_ERROR.into());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

struct AutoLaunch {
    manifest: Option<PathBuf>,
    key: CString,
    enabled: bool,
    deadline: Instant,
    reply: SyncSender<Result<(), String>>,
}

impl AutoLaunch {
    fn check(&self, stop: &AtomicBool) -> Result<(), String> {
        check_stop(stop)?;
        if Instant::now() >= self.deadline {
            return Err(TIMEOUT_ERROR.into());
        }
        Ok(())
    }

    fn submit(self, runtime: &Mutex<Slot>) -> Result<Option<(Owner<'_>, Self)>, String> {
        let mut slot = match runtime.try_lock() {
            Ok(slot) => slot,
            Err(TryLockError::Poisoned(err)) => err.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(BUSY_ERROR.into()),
        };
        match &*slot {
            Slot::Background(tx) => {
                tx.try_send(self).map_err(|err| match err {
                    mpsc::TrySendError::Full(_) => BUSY_ERROR,
                    mpsc::TrySendError::Disconnected(_) => "OpenVR background session closing",
                })?;
                Ok(None)
            }
            Slot::Utility => Err(BUSY_ERROR.into()),
            Slot::Idle => {
                *slot = Slot::Utility;
                Ok(Some((Owner(runtime), self)))
            }
        }
    }

    fn apply(&self, api: &OpenVrApi, stop: &AtomicBool) -> Result<(), String> {
        self.check(stop)?;
        let (add_manifest, _, set_auto_launch) = application_functions(api.get_iface)?;
        if let Some(path) = self
            .manifest
            .as_deref()
            .filter(|p| self.enabled || p.is_file())
        {
            self.check(stop)?;
            add_application_manifest(add_manifest, path, false)?;
        }
        self.check(stop)?;
        // SAFETY: The key is NUL-terminated and the applications table belongs to this session.
        let err = unsafe { set_auto_launch(self.key.as_ptr(), self.enabled) };
        match err {
            VR_APPLICATION_ERROR_NONE => Ok(()),
            VR_APPLICATION_ERROR_UNKNOWN_APPLICATION if !self.enabled => Ok(()),
            _ => Err(format!(
                "OpenVR SetApplicationAutoLaunch failed (code {err})"
            )),
        }
    }

    fn utility(&self, api: &OpenVrApi, stop: &AtomicBool) -> Result<(), String> {
        self.check(stop)?;
        let err = api.initialize(VR_APPLICATION_UTILITY);
        if err != VR_INIT_ERROR_NONE {
            self.check(stop)?;
            return Err(api.init_error(err));
        }
        let _shutdown = Shutdown(api.shutdown);
        self.apply(api, stop)
    }
}

fn service_request(
    requests: &Receiver<AutoLaunch>,
    stop: &AtomicBool,
    run: impl FnOnce(&AutoLaunch) -> Result<(), String>,
) {
    if let Ok(request) = requests.try_recv() {
        let result = request.check(stop).and_then(|()| run(&request));
        let _ = request.reply.try_send(result);
    }
}

/// Live OpenVR client backed by a dynamically loaded `openvr_api` shared library.
pub struct ActionSession<'a, A, const N: usize> {
    // Drop order: disconnect callers, shut down, unload, then admit the next session.
    requests: Receiver<AutoLaunch>,
    _shutdown: Shutdown,
    api: OpenVrApi,
    _owner: Owner<'static>,
    stop: &'a AtomicBool,
    poll_next_event: PollNextEventFn,
    acknowledge_quit: AcknowledgeQuitFn,
    input: *const VrInputFnTable,
    action_set: u64,
    actions: [A; N],
    action_handles: [u64; N],
}

impl<A, const N: usize> std::fmt::Debug for ActionSession<'_, A, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActionSession")
            .field("action_set", &self.action_set)
            .field("action_handles", &self.action_handles)
            .finish()
    }
}

struct OpenVrApi {
    _lib: Library,
    // Both utility and background initializations borrow this API until shutdown.
    _guard: ClientGuard,
    init: VrInitInternalFn,
    shutdown: VrShutdownInternalFn,
    get_iface: VrGetGenericInterfaceFn,
    err_sym: Option<VrGetInitErrorSymbolFn>,
}

impl OpenVrApi {
    fn load(
        lib_path: Option<&Path>,
        check: impl Fn() -> Result<(), String>,
    ) -> Result<Self, String> {
        check()?;
        let guard = ClientGuard::acquire()?;
        let lib = load_library(lib_path)?;
        check()?;
        // SAFETY: Signatures match the OpenVR exports. The API retains the library.
        let (init, shutdown, get_iface, err_sym) = unsafe {
            (
                *lib.get(b"VR_InitInternal\0").map_err(|e| e.to_string())?,
                *lib.get(b"VR_ShutdownInternal\0")
                    .map_err(|e| e.to_string())?,
                *lib.get(b"VR_GetGenericInterface\0")
                    .map_err(|e| e.to_string())?,
                lib.get(b"VR_GetVRInitErrorAsSymbol\0").ok().map(|f| *f),
            )
        };

        Ok(Self {
            _lib: lib,
            _guard: guard,
            init,
            shutdown,
            get_iface,
            err_sym,
        })
    }

    fn initialize(&self, app_type: c_int) -> c_int {
        let mut err = VR_INIT_ERROR_NONE;
        // SAFETY: `err` is a valid out-pointer and the caller owns the process session.
        unsafe { (self.init)(&mut err, app_type) };
        err
    }

    fn init_error(&self, err: c_int) -> String {
        let symbol = self
            .err_sym
            .and_then(|f| {
                // SAFETY: `VR_GetVRInitErrorAsSymbol` returns a static NUL-terminated string.
                let ptr = unsafe { f(err) };
                if ptr.is_null() {
                    None
                } else {
                    // SAFETY: `ptr` is non-null and points to OpenVR's static NUL-terminated error symbol.
                    Some(
                        unsafe { CStr::from_ptr(ptr) }
                            .to_string_lossy()
                            .into_owned(),
                    )
                }
            })
            .unwrap_or_else(|| format!("code {err}"));
        format!("OpenVR VR_InitInternal failed: {symbol}")
    }
}

struct Shutdown(VrShutdownInternalFn);

impl Drop for Shutdown {
    fn drop(&mut self) {
        // SAFETY: Each successful initialization creates one guard dropped before its library.
        unsafe { (self.0)() };
    }
}

fn check_stop(stop: &AtomicBool) -> Result<(), String> {
    if stop.load(Ordering::Relaxed) {
        return Err("OpenVR connection cancelled".into());
    }
    Ok(())
}

impl<'a, A: Copy, const N: usize> ActionSession<'a, A, N> {
    /// Registers the app, identifies this process and resolves its digital inputs.
    /// Supply a trusted OpenVR library or use `None` to search beside the executable
    /// and then via the system loader.
    /// Set `stop` to cancel startup or subsequent polls.
    ///
    /// # Errors
    /// Returns an error on cancellation, a busy client, or a loader, registration or input failure.
    pub fn connect(
        lib_path: Option<&Path>,
        manifest: ActionManifest<'_, A, N>,
        stop: &'a AtomicBool,
    ) -> Result<Self, String> {
        let (owner, requests) = reserve_background(&RUNTIME, stop)?;
        let api = OpenVrApi::load(lib_path, || check_stop(stop))?;
        let mut retries = 0;
        let shutdown = loop {
            check_stop(stop)?;
            match api.initialize(VR_APPLICATION_BACKGROUND) {
                VR_INIT_ERROR_NONE => break Shutdown(api.shutdown),
                VR_INIT_ERROR_DRIVER_WIRELESS_HMD_NOT_CONNECTED | VR_INIT_ERROR_INIT_RETRY
                    if retries < 59 =>
                {
                    retries += 1;
                    for _ in 0..10 {
                        check_stop(stop)?;
                        service_request(&requests, stop, |request| request.utility(&api, stop));
                        thread::sleep(Duration::from_millis(50));
                    }
                }
                err => {
                    check_stop(stop)?;
                    return Err(api.init_error(err));
                }
            }
        };
        let get_iface = api.get_iface;
        check_stop(stop)?;
        let mut iface_err = VR_INIT_ERROR_NONE;
        let mut system = None;
        for (table_name, quit_slot) in IVR_SYSTEM_FN_TABLES {
            check_stop(stop)?;
            iface_err = VR_INIT_ERROR_NONE;
            // SAFETY: `table_name` is NUL-terminated; `iface_err` is a valid out-pointer.
            let candidate =
                unsafe { get_iface(table_name.as_ptr().cast::<c_char>(), &mut iface_err) };
            if !candidate.is_null() && iface_err == VR_INIT_ERROR_NONE {
                system = Some((candidate, quit_slot));
                break;
            }
        }
        let (sys_ptr, quit_slot) = system
            .ok_or_else(|| format!("OpenVR IVRSystem_023/022 unavailable (error {iface_err})"))?;

        check_stop(stop)?;
        // SAFETY: `IVR_INPUT_FN_TABLE` is NUL-terminated; `iface_err` is a valid out-pointer.
        let input_ptr =
            unsafe { get_iface(IVR_INPUT_FN_TABLE.as_ptr().cast::<c_char>(), &mut iface_err) };
        if input_ptr.is_null() || iface_err != VR_INIT_ERROR_NONE {
            return Err(format!(
                "OpenVR IVRInput_010 unavailable (error {iface_err})"
            ));
        }

        // SAFETY: `sys_ptr` points to OpenVR's `VR_IVRSystem_FnTable` array of function pointers.
        let poll_next_event: PollNextEventFn = unsafe {
            let fn_table = sys_ptr.cast::<*const c_void>();
            std::mem::transmute::<*const c_void, PollNextEventFn>(
                *fn_table.add(IVR_SYSTEM_POLL_NEXT_EVENT_SLOT),
            )
        };

        // SAFETY: `quit_slot` belongs to the version of IVRSystem returned above.
        let acknowledge_quit = unsafe {
            std::mem::transmute::<*const c_void, AcknowledgeQuitFn>(
                *sys_ptr.cast::<*const c_void>().add(quit_slot),
            )
        };
        // SteamVR may have launched this process with the desktop auto-launch key.
        check_stop(stop)?;
        Self::register_input_app(
            get_iface,
            manifest.application_manifest,
            manifest.app_key,
            stop,
        )?;
        let mut client = Self {
            requests,
            _shutdown: shutdown,
            api,
            _owner: owner,
            stop,
            poll_next_event,
            acknowledge_quit,
            input: input_ptr.cast::<VrInputFnTable>(),
            action_set: INVALID_HANDLE,
            actions: manifest.actions.map(|(action, _)| action),
            action_handles: [INVALID_HANDLE; N],
        };
        client.set_action_manifest_path(manifest.action_manifest)?;
        client.resolve_handles(manifest.action_set, &manifest.actions)?;
        check_stop(stop)?;
        Ok(client)
    }

    /// Processes at most one pending auto-launch change on the OpenVR owner thread.
    pub fn service_requests(&mut self) {
        service_request(&self.requests, self.stop, |request| {
            request.apply(&self.api, self.stop)
        });
    }

    /// Drains up to 64 events and dispatches rising edges in manifest order.
    /// A quit event skips input and returns [`StepOutcome::Quit`].
    ///
    /// # Errors
    /// Returns an error on cancellation or if SteamVR fails to update or read an action.
    pub fn poll_actions(&mut self, dispatch: impl FnMut(A)) -> Result<StepOutcome, String> {
        crate::poll_actions(self, dispatch)
    }

    fn register_input_app(
        get_iface: VrGetGenericInterfaceFn,
        manifest: &Path,
        app_key: &str,
        stop: &AtomicBool,
    ) -> Result<(), String> {
        let (add_manifest, identify, _) = application_functions(get_iface)?;
        check_stop(stop)?;
        add_application_manifest(add_manifest, manifest, true)?;
        check_stop(stop)?;
        let key = CString::new(app_key).map_err(|_| "application key contains NUL byte")?;
        // SteamVR 2.19 records PID 0 literally instead of resolving it to the calling process.
        // SAFETY: `key` is NUL-terminated and valid for the call.
        let err = unsafe { identify(std::process::id(), key.as_ptr()) };
        if err != VR_APPLICATION_ERROR_NONE {
            return Err(format!("OpenVR IdentifyApplication failed (code {err})"));
        }
        Ok(())
    }
}

/// Updates desktop auto-launch through the live input session or a temporary utility session.
/// A utility session loads the trusted OpenVR library specified by `lib_path` or
/// searches beside the executable and then via the system loader.
/// Call from another thread while the input thread services requests. If supplied,
/// `manifest_path` registers the application permanently before setting auto-launch.
/// Disabling an unknown application succeeds even if its manifest has been removed.
///
/// # Errors
/// Returns an error if the client is busy, the two-second deadline expires, or OpenVR fails.
pub fn configure_application_autolaunch(
    lib_path: Option<&Path>,
    manifest_path: Option<&Path>,
    app_key: &str,
    enabled: bool,
) -> Result<(), String> {
    let deadline = Instant::now() + AUTO_LAUNCH_TIMEOUT;
    let (reply, response) = mpsc::sync_channel(1);
    let request = AutoLaunch {
        manifest: manifest_path.map(Path::to_owned),
        key: CString::new(app_key).map_err(|_| "application key contains NUL byte")?,
        enabled,
        deadline,
        reply,
    };
    if let Some((owner, request)) = request.submit(&RUNTIME)? {
        let path = lib_path.map(Path::to_owned);
        thread::Builder::new()
            .name("openvr-autolaunch".into())
            .spawn(move || {
                let stop = AtomicBool::new(false);
                let result = OpenVrApi::load(path.as_deref(), || request.check(&stop))
                    .and_then(|api| request.utility(&api, &stop));
                drop(owner);
                let _ = request.reply.try_send(result);
            })
            .map_err(|err| format!("Could not start OpenVR auto-launch thread: {err}"))?;
    }
    await_reply(response, deadline)
}

fn await_reply(response: Receiver<Result<(), String>>, deadline: Instant) -> Result<(), String> {
    response
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|err| match err {
            mpsc::RecvTimeoutError::Timeout => TIMEOUT_ERROR,
            mpsc::RecvTimeoutError::Disconnected => {
                "OpenVR auto-launch worker stopped without replying"
            }
        })?
}

fn application_functions(
    get_iface: VrGetGenericInterfaceFn,
) -> Result<
    (
        AddApplicationManifestFn,
        IdentifyApplicationFn,
        SetApplicationAutoLaunchFn,
    ),
    String,
> {
    let mut iface_err = VR_INIT_ERROR_NONE;
    // SAFETY: `IVR_APPLICATIONS_FN_TABLE` is NUL-terminated and `iface_err` is a valid out-pointer.
    let apps_ptr = unsafe {
        get_iface(
            IVR_APPLICATIONS_FN_TABLE.as_ptr().cast::<c_char>(),
            &mut iface_err,
        )
    };
    if apps_ptr.is_null() || iface_err != VR_INIT_ERROR_NONE {
        return Err(format!(
            "OpenVR IVRApplications_007 unavailable (error {iface_err})"
        ));
    }

    // SAFETY: `apps_ptr` points to OpenVR's `VR_IVRApplications_FnTable` function pointer array
    // (`openvr_capi.h`: slots 0, 11 and 17 add the manifest, identify the process and set auto-launch).
    Ok(unsafe {
        let fn_table = apps_ptr.cast::<*const c_void>();
        (
            std::mem::transmute::<*const c_void, AddApplicationManifestFn>(
                *fn_table.add(IVR_APPLICATIONS_ADD_MANIFEST_SLOT),
            ),
            std::mem::transmute::<*const c_void, IdentifyApplicationFn>(
                *fn_table.add(IVR_APPLICATIONS_IDENTIFY_SLOT),
            ),
            std::mem::transmute::<*const c_void, SetApplicationAutoLaunchFn>(
                *fn_table.add(IVR_APPLICATIONS_SET_AUTO_LAUNCH_SLOT),
            ),
        )
    })
}

fn add_application_manifest(
    add_manifest: AddApplicationManifestFn,
    path: &Path,
    temporary: bool,
) -> Result<(), String> {
    let c_manifest = CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| "application manifest path contains NUL byte".to_string())?;
    // SAFETY: `c_manifest` is a NUL-terminated UTF-8 path valid for the duration of the call.
    let err = unsafe { add_manifest(c_manifest.as_ptr(), temporary) };
    match err {
        VR_APPLICATION_ERROR_NONE | VR_APPLICATION_ERROR_APP_KEY_ALREADY_EXISTS => Ok(()),
        _ => Err(format!("OpenVR AddApplicationManifest failed (code {err})")),
    }
}

impl<A: Copy, const N: usize> ActionSession<'_, A, N> {
    fn set_action_manifest_path(&mut self, path: &Path) -> Result<(), String> {
        let c_path = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| "action manifest path contains NUL byte".to_string())?;
        let mut err = VR_INPUT_ERROR_IPC_ERROR;
        let mut tries = 0;
        while err == VR_INPUT_ERROR_IPC_ERROR && tries < 30 {
            self.service_requests();
            check_stop(self.stop)?;
            // SAFETY: `self.input` is a valid `FnTable:IVRInput_010` pointer and `c_path` is NUL-terminated.
            err = unsafe { ((*self.input).set_action_manifest_path)(c_path.as_ptr()) };
            if err == VR_INPUT_ERROR_IPC_ERROR {
                tries += 1;
                thread::sleep(Duration::from_millis(100));
            }
        }
        if err != VR_INPUT_ERROR_NONE {
            return Err(format!("SetActionManifestPath failed (code {err})"));
        }
        Ok(())
    }

    fn resolve_handles(&mut self, set: &str, actions: &[(A, &str); N]) -> Result<(), String> {
        check_stop(self.stop)?;
        let set_c = CString::new(set).map_err(|_| "action set path contains NUL byte")?;
        let mut set_handle = INVALID_HANDLE;
        // SAFETY: `self.input` is valid and `set_handle` is a valid out-pointer.
        let err = unsafe { ((*self.input).get_action_set_handle)(set_c.as_ptr(), &mut set_handle) };
        if err != VR_INPUT_ERROR_NONE || set_handle == INVALID_HANDLE {
            return Err(format!("GetActionSetHandle failed (code {err})"));
        }
        self.action_set = set_handle;

        for (idx, &(_, path)) in actions.iter().enumerate() {
            check_stop(self.stop)?;
            let action_c = CString::new(path).map_err(|_| "action path contains NUL byte")?;
            let mut handle = INVALID_HANDLE;
            // SAFETY: `self.input` is valid and `handle` is a valid out-pointer.
            let err = unsafe { ((*self.input).get_action_handle)(action_c.as_ptr(), &mut handle) };
            if err != VR_INPUT_ERROR_NONE || handle == INVALID_HANDLE {
                return Err(format!("GetActionHandle({path}) failed (code {err})"));
            }
            self.action_handles[idx] = handle;
        }
        Ok(())
    }
}

impl<A: Copy, const N: usize> OpenVrBackend for ActionSession<'_, A, N> {
    type Action = A;

    fn actions(&self) -> &[A] {
        &self.actions
    }

    fn poll_event(&mut self) -> Option<VrEvent> {
        if self.stop.load(Ordering::Acquire) {
            return None;
        }
        let mut raw = VrEventRaw {
            event_type: 0,
            tracked_device_index: 0,
            event_age_seconds: 0.0,
            data: [0; 6],
        };
        // SAFETY: `raw` is properly initialized and sized for `PollNextEvent`.
        let has_event =
            unsafe { (self.poll_next_event)(&mut raw, std::mem::size_of::<VrEventRaw>() as u32) };
        if !has_event || self.stop.load(Ordering::Acquire) {
            return None;
        }
        let event_type = raw.event_type;
        if event_type == VR_EVENT_QUIT {
            // SAFETY: IVRSystem is valid until the worker drops this session.
            unsafe { (self.acknowledge_quit)() };
            Some(VrEvent::Quit)
        } else {
            Some(VrEvent::Other)
        }
    }

    fn update_action_state(&mut self) -> Result<(), String> {
        check_stop(self.stop)?;
        let mut active = VrActiveActionSetRaw {
            action_set: self.action_set,
            restricted_to_device: INVALID_HANDLE,
            secondary_action_set: INVALID_HANDLE,
            padding: 0,
            priority: 0,
        };
        // SAFETY: `self.input` is valid and `active` is a single-element `VRActiveActionSet_t`.
        let err = unsafe {
            ((*self.input).update_action_state)(
                &mut active,
                std::mem::size_of::<VrActiveActionSetRaw>() as u32,
                1,
            )
        };
        if err != VR_INPUT_ERROR_NONE {
            return Err(format!("UpdateActionState failed (code {err})"));
        }
        Ok(())
    }

    fn digital_action_state(&mut self, idx: usize) -> Result<DigitalActionState, String> {
        check_stop(self.stop)?;
        let handle = self.action_handles[idx];
        let mut data = InputDigitalActionDataRaw {
            active: false,
            _pad0: [0; 7],
            active_origin: 0,
            state: false,
            changed: false,
            _pad1: [0; 2],
            update_time: 0.0,
        };
        // SAFETY: `self.input` is valid and `data` is initialized for `GetDigitalActionData`.
        let err = unsafe {
            ((*self.input).get_digital_action_data)(
                handle,
                &mut data,
                std::mem::size_of::<InputDigitalActionDataRaw>() as u32,
                INVALID_HANDLE,
            )
        };
        if err != VR_INPUT_ERROR_NONE {
            return Err(format!("GetDigitalActionData failed (code {err})"));
        }
        check_stop(self.stop)?;
        Ok(DigitalActionState {
            active: data.active,
            changed: data.changed,
            state: data.state,
        })
    }
}

fn load_library(path: Option<&Path>) -> Result<Library, String> {
    let default = if cfg!(windows) {
        "openvr_api.dll"
    } else {
        "libopenvr_api.so"
    };
    let adjacent = if path.is_none() {
        std::env::current_exe()
            .ok()
            .map(|exe| exe.with_file_name(default))
            .filter(|candidate| candidate.is_file())
    } else {
        None
    };
    let path = path.or(adjacent.as_deref()).unwrap_or(Path::new(default));
    #[cfg(target_os = "linux")]
    // SAFETY: Load the OpenVR C API, resolving missing dependencies before the first call.
    let library = unsafe {
        use libloading::os::unix::{Library, RTLD_NOW};
        Library::open(Some(path), RTLD_NOW).map(Into::into)
    };
    #[cfg(windows)]
    // SAFETY: The selected DLL must provide the OpenVR C API.
    let library = unsafe { Library::new(path) };
    library.map_err(|err| format!("failed to load OpenVR library {}: {err}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(deadline: Instant) -> (AutoLaunch, Receiver<Result<(), String>>) {
        let (reply, response) = mpsc::sync_channel(1);
        (
            AutoLaunch {
                manifest: Some("server.vrmanifest".into()),
                key: CString::new("desktop").unwrap(),
                enabled: true,
                deadline,
                reply,
            },
            response,
        )
    }

    #[test]
    fn background_mailbox_runs_on_owner_and_returns_its_error() {
        let runtime = Mutex::new(Slot::Idle);
        let stop = AtomicBool::new(false);
        let (_owner, requests) = reserve_background(&runtime, &stop).unwrap();
        let deadline = Instant::now() + AUTO_LAUNCH_TIMEOUT;
        let (change, reply) = request(deadline);
        thread::scope(|scope| {
            scope.spawn(|| assert!(change.submit(&runtime).unwrap().is_none()));
        });
        assert!(matches!(request(deadline).0.submit(&runtime), Err(err) if err == BUSY_ERROR));
        service_request(&requests, &stop, |change| {
            assert_eq!(change.key.as_bytes(), b"desktop");
            assert_eq!(
                change.manifest.as_deref(),
                Some(Path::new("server.vrmanifest"))
            );
            assert!(change.enabled);
            Err("manifest rejected".into())
        });
        assert_eq!(
            await_reply(reply, deadline).unwrap_err(),
            "manifest rejected"
        );
    }

    #[test]
    fn timed_out_and_cancelled_changes_never_reach_openvr() {
        let runtime = Mutex::new(Slot::Idle);
        let stop = AtomicBool::new(false);
        let (_owner, requests) = reserve_background(&runtime, &stop).unwrap();
        let expired = Instant::now();
        let (change, reply) = request(expired);
        assert!(change.submit(&runtime).unwrap().is_none());
        assert_eq!(await_reply(reply, expired).unwrap_err(), TIMEOUT_ERROR);
        service_request(&requests, &stop, |_| panic!("replayed expired change"));

        let deadline = Instant::now() + AUTO_LAUNCH_TIMEOUT;
        let (change, reply) = request(deadline);
        assert!(change.submit(&runtime).unwrap().is_none());
        stop.store(true, Ordering::Release);
        service_request(&requests, &stop, |_| panic!("ran after stop"));
        assert!(
            await_reply(reply, deadline)
                .unwrap_err()
                .contains("cancelled")
        );
    }

    #[test]
    fn blocked_utility_and_background_teardown_keep_exclusive_ownership() {
        let runtime = Mutex::new(Slot::Idle);
        let stop = AtomicBool::new(false);
        let expired = Instant::now();
        let (change, reply) = request(expired);
        let (utility, _blocked) = change.submit(&runtime).unwrap().unwrap();
        assert_eq!(await_reply(reply, expired).unwrap_err(), TIMEOUT_ERROR);
        let deadline = Instant::now() + AUTO_LAUNCH_TIMEOUT;
        assert!(matches!(request(deadline).0.submit(&runtime), Err(err) if err == BUSY_ERROR));
        drop(utility);

        let (owner, requests) = reserve_background(&runtime, &stop).unwrap();
        let (change, reply) = request(deadline);
        assert!(change.submit(&runtime).unwrap().is_none());
        drop(requests);
        assert!(reserve_background(&runtime, &stop).is_err());
        assert!(request(deadline).0.submit(&runtime).is_err());
        drop(owner);
        assert!(
            await_reply(reply, deadline)
                .unwrap_err()
                .contains("without replying")
        );
        assert!(request(deadline).0.submit(&runtime).unwrap().is_some());
    }

    fn manifest() -> ActionManifest<'static, u8, 1> {
        ActionManifest {
            application_manifest: Path::new("test.vrmanifest"),
            app_key: "test",
            action_manifest: Path::new("actions.json"),
            action_set: "/actions/test",
            actions: [(0, "/actions/test/in/press")],
        }
    }

    #[test]
    fn another_client_blocks_both_session_types_before_library_load() {
        let _client = ClientGuard::acquire().unwrap();
        let Err(busy) = ClientGuard::acquire() else {
            panic!("expected exclusive OpenVR access");
        };
        let path = Some(Path::new("missing-openvr-library"));
        let stop = AtomicBool::new(false);
        let session = ActionSession::connect(path, manifest(), &stop);
        assert_eq!(session.unwrap_err(), busy);
        assert_eq!(
            configure_application_autolaunch(path, None, "test", false).unwrap_err(),
            busy
        );
    }

    #[test]
    fn cancelled_connection_does_not_load_openvr() {
        let err = ActionSession::connect(
            Some(Path::new("missing-openvr-library")),
            manifest(),
            &AtomicBool::new(true),
        )
        .unwrap_err();
        assert!(err.contains("cancelled"));
    }

    #[test]
    fn openvr_retry_error_codes_and_abi_match_openvr_headers() {
        assert_eq!(VR_INPUT_ERROR_IPC_ERROR, 7);
        assert_eq!(VR_INIT_ERROR_INIT_RETRY, 115);
        assert_eq!(IVR_SYSTEM_POLL_NEXT_EVENT_SLOT, 29);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            assert_eq!(std::mem::size_of::<VrEventRaw>(), 60);
            assert_eq!(std::mem::offset_of!(VrEventRaw, data), 12);
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            assert_eq!(std::mem::size_of::<VrEventRaw>(), 64);
            assert_eq!(std::mem::offset_of!(VrEventRaw, data), 16);
        }
    }
}

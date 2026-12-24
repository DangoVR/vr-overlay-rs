//! Windows Graphics Capture for top-level desktop windows.
//!
//! Keep an [`Apartment`] on the capture thread across session restarts. Select a
//! [`Target`], start [`Capture`] with a BGRA-capable D3D11 device, then poll
//! [`Capture::next_frame`] and copy the client region before returning each frame.

use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat};
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{
    RO_INIT_MULTITHREADED, RO_INIT_SINGLETHREADED, RoInitialize, RoUninitialize,
};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Error, HSTRING, Interface, PCWSTR, PWSTR, Result as WinResult, factory};

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: Only owned snapshot and process handles enter this wrapper.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn parent_pid() -> WinResult<u32> {
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: The sized output and snapshot remain live throughout enumeration.
    unsafe {
        let snapshot = Handle(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?);
        Process32FirstW(snapshot.0, &mut entry)?;
        while entry.th32ProcessID != std::process::id() {
            Process32NextW(snapshot.0, &mut entry)?;
        }
    }
    Ok(entry.th32ParentProcessID)
}

fn image(process: HANDLE) -> WinResult<Vec<u16>> {
    let mut path = vec![0; 32768];
    let mut len = path.len() as u32;
    // SAFETY: The length counts writable UTF-16 code units, not bytes.
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut len,
        )?
    };
    path.truncate(len as usize);
    Ok(path)
}

fn created(process: HANDLE) -> WinResult<u64> {
    let mut times = [FILETIME::default(); 4];
    let [start, exit, kernel, user] = &mut times;
    // SAFETY: Four distinct FILETIME outputs and a queryable process handle.
    unsafe { GetProcessTimes(process, start, exit, kernel, user)? };
    Ok((u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime))
}

/// How to select between visible, unowned windows of the requested class.
#[derive(Clone, Copy)]
pub enum Title<'a> {
    /// Require the given title.
    Exact(&'a str),
    /// Fall back to the first eligible window if no title matches.
    Prefer(&'a str),
}

/// A top-level window and a handle to its original process.
pub struct Target {
    process: Handle,
    pid: u32,
    hwnd: HWND,
}

impl Target {
    /// Select a window in a caller-trusted process, such as `std::process::id()`.
    /// Use [`Self::parent`] instead for a PID supplied to a helper process.
    pub fn find(pid: u32, class: &str, title: Title<'_>) -> WinResult<Self> {
        let class = HSTRING::from(class);
        let (expected, fallback_allowed) = match title {
            Title::Exact(text) => (text, false),
            Title::Prefer(text) => (text, true),
        };
        // Leave space for an extra character so a longer title cannot match by truncation.
        let mut buf = vec![0u16; expected.len() + 2];
        // SAFETY: Class and title storage remain live throughout enumeration.
        unsafe {
            let process = Handle(OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )?);
            let mut after = None;
            let mut fallback = None;
            loop {
                let hwnd = match FindWindowExW(None, after, &class, PCWSTR::null()) {
                    Ok(hwnd) => hwnd,
                    Err(_) => {
                        let hwnd =
                            fallback.ok_or_else(|| Error::new(E_FAIL, "No matching window"))?;
                        return Ok(Self { process, pid, hwnd });
                    }
                };
                after = Some(hwnd);
                let mut owner = 0;
                GetWindowThreadProcessId(hwnd, Some(&mut owner));
                if owner != pid || GetWindow(hwnd, GW_OWNER).is_ok() || !Self::capturable(hwnd) {
                    continue;
                }
                let len = GetWindowTextW(hwnd, &mut buf) as usize;
                if buf[..len].iter().copied().eq(expected.encode_utf16()) {
                    return Ok(Self { process, pid, hwnd });
                }
                if fallback_allowed && fallback.is_none() {
                    fallback = Some(hwnd);
                }
            }
        }
    }

    /// Accept the current process or a parent verified by [`Self::parent`].
    pub fn current_or_parent(pid: u32, class: &str, title: Title<'_>) -> WinResult<Self> {
        if pid == std::process::id() {
            Self::find(pid, class, title)
        } else {
            Self::parent(pid, class, title)
        }
    }

    /// Require a live parent running the same executable as this helper.
    pub fn parent(pid: u32, class: &str, title: Title<'_>) -> WinResult<Self> {
        if pid != parent_pid()? {
            return Err(Error::new(
                E_ACCESSDENIED,
                "Desktop PID is not the overlay parent",
            ));
        }
        let target = Self::find(pid, class, title)?;
        // SAFETY: This pseudo-handle is valid throughout the helper's lifetime.
        let helper = unsafe { GetCurrentProcess() };
        // A process started after us cannot be our parent even if its PID was reused.
        if created(target.process.0)? > created(helper)?
            || image(target.process.0)? != image(helper)?
        {
            return Err(Error::new(E_ACCESSDENIED, "Desktop process changed"));
        }
        Ok(target)
    }

    /// Full Win32 executable path of the process selected by [`Self::find`].
    pub fn image_path(&self) -> WinResult<std::ffi::OsString> {
        use std::os::windows::ffi::OsStringExt;
        Ok(std::ffi::OsString::from_wide(&image(self.process.0)?))
    }

    /// Window handle for additional window-scoped input or accessibility APIs.
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Check the original process is alive and still owns this handle.
    pub fn owns_window(&self) -> bool {
        let mut pid = 0;
        // SAFETY: Both calls accept stale HWNDs or exited processes and report failure.
        unsafe {
            GetWindowThreadProcessId(self.hwnd, Some(&mut pid));
            pid == self.pid && WaitForSingleObject(self.process.0, 0) == WAIT_TIMEOUT
        }
    }

    fn capturable(hwnd: HWND) -> bool {
        let mut cloaked = 0u32;
        let mut rect = RECT::default();
        // SAFETY: Both output buffers match the attribute and client rectangle types.
        unsafe {
            IsWindowVisible(hwnd).as_bool()
                && !IsIconic(hwnd).as_bool()
                && DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_CLOAKED,
                    (&raw mut cloaked).cast(),
                    size_of::<u32>() as u32,
                )
                .is_ok()
                && cloaked == 0
                && GetClientRect(hwnd, &mut rect).is_ok()
                && rect.right > rect.left
                && rect.bottom > rect.top
        }
    }

    fn visible(&self) -> WinResult<()> {
        if self.owns_window() && Self::capturable(self.hwnd) {
            Ok(())
        } else {
            Err(Error::new(E_FAIL, "Desktop window is unavailable"))
        }
    }
}

/// Thread-local WinRT guard. Keep it alive across captures: the final
/// `RoUninitialize` can unload DLLs whose factories windows-rs still caches.
pub struct Apartment(std::marker::PhantomData<*const ()>);

impl Apartment {
    /// Enter the existing apartment, preferring MTA for an uninitialized thread.
    pub fn enter() -> WinResult<Self> {
        // SAFETY: Match the calling thread's apartment and balance one successful init.
        unsafe {
            match RoInitialize(RO_INIT_MULTITHREADED) {
                Err(e) if e.code() == RPC_E_CHANGED_MODE => RoInitialize(RO_INIT_SINGLETHREADED)?,
                other => other?,
            }
        }
        Ok(Self(std::marker::PhantomData))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: This guard cannot move to another thread and outlives all captures.
        unsafe { RoUninitialize() };
    }
}

/// Temporarily disable DPI virtualization for physical client and screen coordinates.
pub struct PhysicalPixels(DPI_AWARENESS_CONTEXT);

impl PhysicalPixels {
    /// Restore the previous thread context on drop.
    pub fn enter() -> WinResult<Self> {
        // SAFETY: A thread-local change, restored on every exit from the calling scope.
        let old =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        if old.0.is_null() {
            return Err(Error::from_thread());
        }
        Ok(Self(old))
    }
}

impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        // SAFETY: This is the previous context returned on this thread.
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

/// Visible client pixels within a capture texture, excluding the window frame.
#[derive(Clone, Copy)]
pub struct Client {
    offset: [i32; 2],
    /// Width and height in physical pixels.
    pub size: [u32; 2],
    /// Texture coordinates for `CopySubresourceRegion`.
    pub region: D3D11_BOX,
}

impl Client {
    fn measure(hwnd: HWND, frame: SizeInt32) -> WinResult<Self> {
        let _dpi = PhysicalPixels::enter()?;
        let mut bounds = RECT::default();
        let mut client = RECT::default();
        let mut origin = POINT::default();
        // SAFETY: All output buffers match their Win32 types and remain live for the calls.
        unsafe {
            GetClientRect(hwnd, &mut client)?;
            ClientToScreen(hwnd, &mut origin).ok()?;
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut bounds).cast(),
                size_of::<RECT>() as u32,
            )?;
            if bounds.right - bounds.left != frame.Width
                || bounds.bottom - bounds.top != frame.Height
            {
                GetWindowRect(hwnd, &mut bounds)?;
            }
        }
        Self::clip(origin.x - bounds.left, origin.y - bounds.top, client, frame)
    }

    fn clip(x: i32, y: i32, client: RECT, frame: SizeInt32) -> WinResult<Self> {
        // A maximized client can extend behind the invisible resize border.
        let left = x.max(0);
        let top = y.max(0);
        let right = (x + client.right).min(frame.Width);
        let bottom = (y + client.bottom).min(frame.Height);
        if right <= left || bottom <= top {
            return Err(Error::new(E_FAIL, "Empty desktop client area"));
        }
        Ok(Self {
            offset: [left - x, top - y],
            size: [(right - left) as u32, (bottom - top) as u32],
            region: D3D11_BOX {
                left: left as u32,
                top: top as u32,
                right: right as u32,
                bottom: bottom as u32,
                front: 0,
                back: 1,
            },
        })
    }

    fn point(&self, [x, y]: [f32; 2]) -> POINT {
        let pixel = |t: f32, n: u32| ((t * n as f32) as u32).min(n - 1) as i32;
        POINT {
            x: self.offset[0] + pixel(x, self.size[0]),
            y: self.offset[1] + pixel(y, self.size[1]),
        }
    }
}

struct Lease(Option<Direct3D11CaptureFrame>);

impl Lease {
    fn frame(&self) -> WinResult<&Direct3D11CaptureFrame> {
        self.0.as_ref().ok_or_else(|| E_POINTER.into())
    }

    fn close(mut self) -> WinResult<()> {
        self.0.take().ok_or(E_POINTER)?.Close()
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(frame) = self.0.take() {
            let _ = frame.Close();
        }
    }
}

/// A frame borrowed from the WGC pool. Return it before polling again.
pub struct Frame {
    lease: Lease,
    /// Client crop measured for this frame.
    pub client: Client,
}

impl Frame {
    /// Use this BGRA texture only until the frame is closed or dropped.
    pub fn texture(&self) -> WinResult<ID3D11Texture2D> {
        let surface: IDirect3DDxgiInterfaceAccess = self.lease.frame()?.Surface()?.cast()?;
        // SAFETY: The frame pool uses a D3D11 device and a BGRA surface.
        unsafe { surface.GetInterface() }
    }

    /// Return the frame to WGC and report close failures.
    pub fn close(self) -> WinResult<()> {
        self.lease.close()
    }
}

/// Read-only notification shared with the WGC closed callback.
pub struct Closed(AtomicBool);

impl Closed {
    /// Whether Windows reported the capture item closed.
    pub fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// A free-threaded WGC pool and the pointer state for its current client crop.
pub struct Capture {
    target: Target,
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    pool_size: SizeInt32,
    item: GraphicsCaptureItem,
    closed: Arc<Closed>,
    token: i64,
    device: IDirect3DDevice,
    client: Option<Client>,
    down: bool,
    last_pos: Option<POINT>,
}

fn capture_device(device: &ID3D11Device) -> WinResult<IDirect3DDevice> {
    let dxgi: IDXGIDevice = device.cast()?;
    // SAFETY: The DXGI interface belongs to the supplied D3D11 device.
    unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()
}

impl Capture {
    /// Start cursor-free capture on an initialized WinRT thread.
    pub fn start(target: Target, device: &ID3D11Device) -> WinResult<Self> {
        target.visible()?;
        if !GraphicsCaptureSession::IsSupported()? {
            return Err(Error::new(
                E_NOTIMPL,
                "Windows Graphics Capture is unavailable",
            ));
        }
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // SAFETY: The item is bound to the validated HWND.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(target.hwnd)? };
        target.visible()?;
        let device = capture_device(device)?;
        let pool_size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, FORMAT, 2, pool_size)?;
        let session = pool.CreateCaptureSession(&item).inspect_err(|_| {
            let _ = pool.Close();
        })?;
        let _ = session.SetIsCursorCaptureEnabled(false);
        let closed = Arc::new(Closed(AtomicBool::new(false)));
        let notify = Arc::clone(&closed);
        let token = item
            .Closed(&TypedEventHandler::new(move |_, _| {
                notify.0.store(true, Ordering::Relaxed);
                Ok(())
            }))
            .inspect_err(|_| {
                let _ = session.Close();
                let _ = pool.Close();
            })?;
        let window = Self {
            target,
            session,
            pool,
            pool_size,
            item,
            closed,
            token,
            device,
            client: None,
            down: false,
            last_pos: None,
        };
        window.session.StartCapture()?;
        Ok(window)
    }

    fn ready(&self) -> WinResult<()> {
        if self.closed.get() {
            return Err(Error::new(E_FAIL, "Window capture closed"));
        }
        self.target.visible()
    }

    /// Move capture to another D3D11 device without reopening the window.
    pub fn switch_device(&mut self, device: &ID3D11Device) -> WinResult<()> {
        let device = capture_device(device)?;
        self.pool.Recreate(&device, FORMAT, 2, self.pool_size)?;
        let _ = self.device.Close();
        self.device = device;
        Ok(())
    }

    /// The selected window and process identity.
    pub fn target(&self) -> &Target {
        &self.target
    }

    /// Observe closure without keeping the session alive.
    pub fn closed(&self) -> &Arc<Closed> {
        &self.closed
    }

    /// True until the first frame, and again after each resize.
    pub fn awaiting_frame(&self) -> bool {
        self.client.is_none()
    }

    /// Poll without blocking, discarding an older queued frame when both slots are full.
    /// A resize cancels pointer input and returns `None` while the pool refills.
    pub fn next_frame(&mut self) -> WinResult<Option<Frame>> {
        self.ready()?;
        let mut latest = None;
        for _ in 0..2 {
            match self.pool.TryGetNextFrame() {
                Ok(frame) => {
                    if let Some(stale) = latest.replace(Lease(Some(frame))) {
                        stale.close()?;
                    }
                }
                // windows-rs reports a successful null interface as S_OK.
                Err(e) if e.code() == S_OK => break,
                Err(e) => return Err(e),
            }
        }
        let Some(lease) = latest else {
            return Ok(None);
        };
        let size = lease.frame()?.ContentSize()?;
        if size.Width <= 0 || size.Height <= 0 {
            lease.close()?;
            return Ok(None);
        }
        if size != self.pool_size {
            lease.close()?;
            self.pool.Recreate(&self.device, FORMAT, 2, size)?;
            self.pool_size = size;
            self.pointer(None, false, 0.0)?;
            self.client = None;
            return Ok(None);
        }
        let client = match Client::measure(self.target.hwnd, size) {
            Ok(client) => client,
            Err(_) if self.target.visible().is_ok() => {
                // During restore or resize animations DWM bounds can briefly disagree with the frame.
                lease.close()?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        self.client = Some(client);
        Ok(Some(Frame { lease, client }))
    }

    fn post(&self, msg: u32, flags: usize, point: POINT) -> WinResult<()> {
        let pos = u32::from(point.x as u16) | (u32::from(point.y as u16) << 16);
        if !self.target.owns_window() {
            return Err(Error::new(E_ACCESSDENIED, "Desktop window changed"));
        }
        // SAFETY: Only scalar mouse messages, addressed directly to the original HWND.
        unsafe {
            PostMessageW(
                Some(self.target.hwnd),
                msg,
                WPARAM(flags),
                LPARAM(pos as isize),
            )
        }
    }

    /// Post normalized top-left client input and wheel notches to this window only.
    /// `None` cancels a drag and leaves the window. A completed click returns its
    /// physical client coordinates for optional keyboard focus handling.
    pub fn pointer(
        &mut self,
        point: Option<[f32; 2]>,
        down: bool,
        scroll: f32,
    ) -> WinResult<Option<POINT>> {
        let Some(point) = point else {
            if self.down {
                self.post(WM_CANCELMODE, 0, POINT::default())?;
                self.post(WM_LBUTTONUP, 0, POINT { x: -1, y: -1 })?;
                self.down = false;
            }
            if self.last_pos.is_some() {
                self.post(WM_MOUSELEAVE, 0, POINT::default())?;
            }
            self.last_pos = None;
            return Ok(None);
        };
        self.ready()?;
        let Some(client) = &self.client else {
            return Ok(None);
        };
        let mut pos = client.point(point);
        if self.last_pos != Some(pos) || down != self.down {
            self.post(WM_MOUSEMOVE, usize::from(self.down), pos)?;
            self.last_pos = Some(pos);
        }
        let mut click = None;
        if down != self.down {
            let msg = if down { WM_LBUTTONDOWN } else { WM_LBUTTONUP };
            self.post(msg, usize::from(down), pos)?;
            self.down = down;
            click = (!down).then_some(pos);
        }
        let delta = (scroll * WHEEL_DELTA as f32).round() as i16;
        if delta != 0 {
            let _dpi = PhysicalPixels::enter()?;
            // SAFETY: WM_MOUSEWHEEL requires signed screen coordinates.
            unsafe { ClientToScreen(self.target.hwnd, &mut pos).ok()? };
            self.post(
                WM_MOUSEWHEEL,
                (usize::from(delta as u16) << 16) | usize::from(down),
                pos,
            )?;
        }
        Ok(click)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pointer(None, false, 0.0);
        let _ = self.item.RemoveClosed(self.token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
        let _ = self.device.Close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipped_client_maps_pointer_to_visible_pixels() {
        let client = RECT {
            right: 110,
            bottom: 100,
            ..Default::default()
        };
        let frame = SizeInt32 {
            Width: 100,
            Height: 80,
        };
        let crop = Client::clip(-4, 8, client, frame).unwrap();
        assert_eq!(crop.size, [100, 72]);
        assert_eq!((crop.region.left, crop.region.top), (0, 8));
        assert_eq!(crop.point([0.0, 0.0]), POINT { x: 4, y: 0 });
        assert_eq!(crop.point([1.0, 1.0]), POINT { x: 103, y: 71 });
        assert!(Client::clip(100, 0, client, frame).is_err());
    }
}

//! One game's pictures: Luch's DLL (hook.cpp) put into it, the textures and the fence shared with it, and each frame
//! taken as the game's GPU finishes it. The DLL draws the frame as the encoder wants it (NV12 at the stream's size) in
//! the game's own process and on its own queue: what is drawn there does not wait behind the game's next frame, as
//! our own work on a loaded GPU does (docs/design.md). No administrator needed.

use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{s, w, Interface, PCSTR};
use windows::Win32::Foundation::{
    CloseHandle, DuplicateHandle, DUPLICATE_SAME_ACCESS, GENERIC_ALL, HANDLE, INVALID_HANDLE_VALUE,
    LUID, WAIT_OBJECT_0,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Device5, ID3D11DeviceContext, ID3D11Fence, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_FENCE_FLAG_SHARED,
    D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory4, IDXGIResource1,
    DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE,
};
use windows::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LoadLibraryExW, DONT_RESOLVE_DLL_REFERENCES,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, VirtualAllocEx, VirtualFreeEx,
    FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
    PAGE_READWRITE,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateRemoteThread, GetCurrentProcess, OpenProcess, WaitForSingleObject,
    LPTHREAD_START_ROUTINE, PROCESS_CREATE_THREAD, PROCESS_DUP_HANDLE, PROCESS_QUERY_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE,
};

use super::super::hdr::Light;
use super::Pointer;
use crate::pipeline::Want;

const SLOTS: usize = 6;
/// The largest side of the pointer's picture.
pub const CURSOR: usize = 128;
const CODE: usize = 32768;

const DESCRIBED: i32 = 1;
const READY: i32 = 2;
const STOP: i32 = 3;
const OUT: i32 = 4;

/// Shared::api of a Vulkan game: its pictures come as they are, for `Pq` to draw.
const VULKAN: u32 = 1;
/// Shared::err: a Vulkan game changed its picture's size.
const CHANGED: i32 = 0x2fff_ffff;

#[repr(C)]
struct Slot {
    present: i64,
    n: i64,
}

/// section.h's Shared.
#[repr(C)]
struct Shared {
    size: u32,
    state: AtomicI32,
    err: AtomicI32,
    errline: AtomicI32,
    luid: LUID,
    w: u32,
    h: u32,
    fmt: u32,
    api: u32,
    changed: AtomicI32,
    outw: u32,
    outh: u32,
    fps: u32,
    ten: u32,
    screen_hdr: u32,
    white: f32,
    on: AtomicI32,
    hwnd: u64,
    tex: [u64; SLOTS],
    fence: u64,
    host: u64,
    busy: [AtomicI32; SLOTS],
    slot: [Slot; SLOTS],
    presents: AtomicI64,
    taken: AtomicI64,
    nofree: AtomicI64,
    ticks: AtomicI64,
    maxticks: AtomicI64,
    cursor_on: AtomicI32,
    cursor_seq: AtomicI32,
    cursor: [f32; 4],
    cursor_w: u32,
    cursor_h: u32,
    vs: u32,
    y: u32,
    uv: u32,
    pad: u32,
    code: [u8; CODE],
    pixels: [u32; CURSOR * CURSOR],
}

/// The DLL, built from hook.cpp by build.rs and carried in luch-win.exe.
static DLL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/luch-game.dll"));

/// The DLL as a file, for the game to load: in Luch's own folder, under a name that says its content. A game keeps
/// it loaded after a show, so another version of Luch has another file.
pub fn dll() -> Result<std::path::PathBuf, String> {
    use ring::digest::{digest, SHA256};
    let hash: String = digest(&SHA256, DLL).as_ref()[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let dir = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .ok_or("no LOCALAPPDATA")?
        .join("Luch")
        .join("game");
    let at = dir.join(format!("luch-game-{hash}.dll"));
    // Never one somebody else put there: read before every use.
    if std::fs::read(&at).is_ok_and(|b| b == DLL) {
        return Ok(at);
    }
    let said = |e: std::io::Error| format!("{}: {e}", at.display());
    std::fs::create_dir_all(&dir).map_err(said)?;
    // Older versions' files that no game holds any more.
    for f in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = f.file_name().to_string_lossy().into_owned();
        if !name.starts_with("luch-game-") {
            continue;
        }
        let _ = std::fs::remove_file(f.path());
    }
    std::fs::write(&at, DLL).map_err(said)?;
    Ok(at)
}

/// The three shaders' bytecode, compiled once: by d3dcompiler_47.dll, a part of Windows.
pub fn shaders() -> Result<&'static [Vec<u8>; 3], String> {
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    static MADE: std::sync::OnceLock<Result<[Vec<u8>; 3], String>> = std::sync::OnceLock::new();
    type Compile = unsafe extern "system" fn(
        *const c_void,
        usize,
        PCSTR,
        *const c_void,
        *const c_void,
        PCSTR,
        PCSTR,
        u32,
        u32,
        *mut Option<ID3DBlob>,
        *mut Option<ID3DBlob>,
    ) -> windows::core::HRESULT;
    let text = include_str!("shader.hlsl");
    MADE.get_or_init(|| {
        // SAFETY: a system DLL from the system's folder, its documented function called with its own signature; the
        // blobs are read within their size.
        unsafe {
            let lib = LoadLibraryExW(
                w!("d3dcompiler_47.dll"),
                None,
                windows::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
            .map_err(|e| format!("d3dcompiler_47: {e}"))?;
            let f = GetProcAddress(lib, s!("D3DCompile")).ok_or("no D3DCompile")?;
            let compile: Compile = std::mem::transmute(f);
            let one = |entry: PCSTR, target: PCSTR| -> Result<Vec<u8>, String> {
                let (mut code, mut errors) = (None, None);
                compile(
                    text.as_ptr().cast(),
                    text.len(),
                    PCSTR::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    entry,
                    target,
                    0,
                    0,
                    &mut code,
                    &mut errors,
                )
                .ok()
                .map_err(|e| format!("shader: {e}"))?;
                let b = code.ok_or("shader: no code")?;
                Ok(
                    std::slice::from_raw_parts(b.GetBufferPointer().cast(), b.GetBufferSize())
                        .to_vec(),
                )
            };
            Ok([
                one(s!("vs"), s!("vs_5_0"))?,
                one(s!("luma"), s!("ps_5_0"))?,
                one(s!("chroma"), s!("ps_5_0"))?,
            ])
        }
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// A kernel handle closed with it.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: a handle of ours, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The section, mapped here. Letting go of it does not stop the DLL: `Direct` does.
pub struct Section {
    s: *mut Shared,
    handle: Owned,
    /// The pointer as last told, for what is drawn here.
    pointer: Mutex<Option<(Pointer, [f32; 4])>>,
}

// SAFETY: shared memory made for two processes: its changing fields are atomic, or written by one side alone.
unsafe impl Send for Section {}
// SAFETY: as above.
unsafe impl Sync for Section {}

impl Section {
    fn shared(&self) -> &Shared {
        // SAFETY: mapped for the life of `self`.
        unsafe { &*self.s }
    }

    /// Whether the DLL still takes pictures.
    pub fn alive(&self) -> bool {
        let s = self.shared();
        s.state.load(Ordering::Relaxed) == READY && s.err.load(Ordering::Relaxed) == 0
    }

    /// Pictures wanted from now on, or not.
    pub fn on(&self, on: bool) {
        self.shared().on.store(on as i32, Ordering::Relaxed);
    }

    /// The pointer over the game, for the picture drawn here (a Vulkan game's).
    pub fn pointer(&self, p: Option<(Pointer, [f32; 4])>) {
        *self.pointer.lock().unwrap_or_else(|p| p.into_inner()) = p;
    }

    /// The pointer over the game: where it is in the window (x, y, width, height as parts of it), None for none.
    pub fn pointer_at(&self, at: Option<[f32; 4]>) {
        if let Some(a) = at {
            // SAFETY: plain numbers the DLL reads; a torn read moves the pointer for one frame.
            unsafe { std::ptr::write_volatile(&raw mut (*self.s).cursor, a) };
        }
        self.shared()
            .cursor_on
            .store(at.is_some() as i32, Ordering::Relaxed);
    }

    /// The pointer's picture, `CURSOR` a side at most.
    pub fn pointer_is(&self, (w, h): (u32, u32), pixels: &[u32]) {
        let n = (w as usize * h as usize)
            .min(pixels.len())
            .min(CURSOR * CURSOR);
        // SAFETY: within the section's array; the DLL copies it when the number below goes up.
        unsafe {
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), (&raw mut (*self.s).pixels).cast(), n);
            std::ptr::write_volatile(&raw mut (*self.s).cursor_w, w);
            std::ptr::write_volatile(&raw mut (*self.s).cursor_h, h);
        }
        self.shared().cursor_seq.fetch_add(1, Ordering::Release);
    }
}

impl Drop for Section {
    fn drop(&mut self) {
        // SAFETY: mapped once, unmapped once.
        let _ = unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.s.cast(),
            })
        };
    }
}

pub struct Direct {
    process: Owned,
    section: Arc<Section>,
    fence: Option<ID3D11Fence>,
    event: Owned,
    tex: Vec<ID3D11Texture2D>,
    held: Option<usize>,
    /// Of each slot's picture (its number), when the game's GPU had drawn it, in QPC ticks.
    drawn: [(i64, i64); SLOTS],
    /// When the fence was last looked at.
    looked: i64,
    /// The game is drawn on another GPU than the one that encodes.
    bridge: Option<super::super::bridge::Bridge>,
    /// A Vulkan game's pictures are drawn here.
    draw: Option<super::super::pq::Pq>,
    changed: i32,
    pub want: Want,
}

// SAFETY: the D3D11 device is multithread-protected (dda::device), the handles belong to the process.
unsafe impl Send for Direct {}

/// What stopped or never started the taking, in words for the log. `Busy`: another Luch's, or the last show's DLL is
/// still letting go.
#[derive(Debug)]
pub enum Refused {
    Busy,
    Said(String),
}

impl From<String> for Refused {
    fn from(s: String) -> Self {
        Refused::Said(s)
    }
}

impl Direct {
    /// The DLL into the game `pid` whose window is `hwnd`, and its pictures on `dev` as `want` says.
    pub fn attach(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        pid: u32,
        hwnd: isize,
        want: Want,
        light: Light,
    ) -> Result<Direct, Refused> {
        let code = shaders()?;
        let file = dll()?;
        let at = |step: &'static str| move |e: windows::core::Error| format!("{step}: {e}");
        // SAFETY: Win32 calls on handles made here; the section is mapped for the life of `Direct` and written before
        // the DLL sees it; the remote thread runs LoadLibraryW, whose address is the same in every 64-bit process,
        // and then the DLL's own export at its place in the game.
        unsafe {
            let process = Owned(
                OpenProcess(
                    PROCESS_CREATE_THREAD
                        | PROCESS_VM_OPERATION
                        | PROCESS_VM_WRITE
                        | PROCESS_VM_READ
                        | PROCESS_DUP_HANDLE
                        | PROCESS_QUERY_INFORMATION
                        | PROCESS_SYNCHRONIZE,
                    false,
                    pid,
                )
                .map_err(at("OpenProcess"))?,
            );
            let handle = Owned(
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    None,
                    PAGE_READWRITE,
                    0,
                    std::mem::size_of::<Shared>() as u32,
                    None,
                )
                .map_err(at("CreateFileMapping"))?,
            );
            let s = MapViewOfFile(handle.0, FILE_MAP_ALL_ACCESS, 0, 0, 0)
                .Value
                .cast::<Shared>();
            if s.is_null() {
                return Err(at("MapViewOfFile")(windows::core::Error::from_thread()).into());
            }
            let event = Owned(CreateEventW(None, false, false, None).map_err(at("CreateEvent"))?);
            let mut d = Direct {
                process,
                section: Arc::new(Section {
                    s,
                    handle,
                    pointer: Mutex::new(None),
                }),
                fence: None,
                event,
                tex: Vec::new(),
                held: None,
                drawn: [(0, 0); SLOTS],
                looked: 0,
                bridge: None,
                draw: None,
                changed: 0,
                want,
            };
            (*s).size = std::mem::size_of::<Shared>() as u32;
            ((*s).outw, (*s).outh, (*s).fps) = (want.width, want.height, want.fps.max(1));
            (*s).ten = want.ten as u32;
            (*s).screen_hdr = light.hdr as u32;
            (*s).white = light.white;
            (*s).hwnd = hwnd as u64;
            let mut end = 0;
            for (c, len) in code
                .iter()
                .zip([&raw mut (*s).vs, &raw mut (*s).y, &raw mut (*s).uv])
            {
                if end + c.len() > CODE {
                    return Err("the shaders are too long".to_string().into());
                }
                std::ptr::copy_nonoverlapping(
                    c.as_ptr(),
                    (&raw mut (*s).code).cast::<u8>().add(end),
                    c.len(),
                );
                *len = c.len() as u32;
                end += c.len();
            }
            (*s).host = d.give(GetCurrentProcess()).map_err(at("our process"))?;

            // The DLL loaded by the game itself.
            use std::os::windows::ffi::OsStrExt;
            let path: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
            let bytes = path.len() * 2;
            let mem = VirtualAllocEx(
                d.process.0,
                None,
                bytes,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            );
            if mem.is_null() {
                return Err(at("VirtualAllocEx")(windows::core::Error::from_thread()).into());
            }
            let load = GetProcAddress(
                GetModuleHandleW(w!("kernel32.dll")).map_err(at("kernel32"))?,
                s!("LoadLibraryW"),
            );
            let run = |start: LPTHREAD_START_ROUTINE, arg: *const c_void| {
                CreateRemoteThread(d.process.0, None, 0, start, Some(arg), 0, None).map(Owned)
            };
            let r = WriteProcessMemory(d.process.0, mem, path.as_ptr().cast(), bytes, None)
                .and_then(|()| {
                    run(
                        std::mem::transmute::<
                            Option<unsafe extern "system" fn() -> isize>,
                            LPTHREAD_START_ROUTINE,
                        >(load),
                        mem,
                    )
                });
            let loaded = r
                .as_ref()
                .is_ok_and(|t| WaitForSingleObject(t.0, 10_000) == WAIT_OBJECT_0);
            // Still being read by a loader that did not answer: left where it is.
            if loaded || r.is_err() {
                let _ = VirtualFreeEx(d.process.0, mem, 0, MEM_RELEASE);
            }
            r.map_err(at("the loading thread"))?;
            let name = file
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let base = super::modules(pid)
                .into_iter()
                .find(|m| m.0.to_lowercase().ends_with(&name))
                .ok_or("the game did not load the DLL".to_string())?
                .1;
            let start = d_export(&path)?;
            let theirs = d.give(d.section.handle.0).map_err(at("the section"))?;
            run(
                std::mem::transmute::<usize, LPTHREAD_START_ROUTINE>(base + start),
                theirs as *const c_void,
            )
            .map_err(at("the DLL's thread"))?;
            let since = Instant::now();
            loop {
                match (*s).state.load(Ordering::Acquire) {
                    DESCRIBED => break,
                    OUT if (*s).err.load(Ordering::Relaxed) as u32 == 0x8007_0005 => {
                        return Err(Refused::Busy)
                    }
                    OUT => return Err(d.trouble().into()),
                    _ if since.elapsed() > Duration::from_secs(3) => {
                        return Err(format!(
                            "no picture of the game's within 3 s ({} seen)",
                            (*s).presents.load(Ordering::Relaxed)
                        )
                        .into())
                    }
                    _ => std::thread::sleep(Duration::from_millis(5)),
                }
            }

            // The textures, on the GPU the game is drawn on.
            let ours = dev
                .cast::<IDXGIDevice>()
                .and_then(|x| x.GetAdapter())
                .and_then(|a| a.GetDesc())
                .map_err(at("our GPU"))?
                .AdapterLuid;
            let format = if want.ten {
                DXGI_FORMAT_P010
            } else {
                DXGI_FORMAT_NV12
            };
            let (dev, gctx) = if ours == (*s).luid {
                (dev.clone(), ctx.clone())
            } else {
                let a: IDXGIAdapter1 = CreateDXGIFactory1::<IDXGIFactory4>()
                    .and_then(|f| f.EnumAdapterByLuid((*s).luid))
                    .map_err(at("the game's GPU"))?;
                let (gd, gc) =
                    super::super::dda::device(&a).map_err(at("a device on the game's GPU"))?;
                d.bridge = Some(
                    super::super::bridge::Bridge::new(
                        (&gd, &gc),
                        (dev, ctx),
                        (want.width, want.height),
                        format,
                    )
                    .map_err(at("the bridge from the game's GPU"))?,
                );
                (gd, gc)
            };
            let mut fence: Option<ID3D11Fence> = None;
            dev.cast::<ID3D11Device5>()
                .and_then(|d5| d5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence))
                .map_err(at("CreateFence"))?;
            let fence = fence.ok_or("no fence".to_string())?;
            let h = Owned(
                fence
                    .CreateSharedHandle(None, GENERIC_ALL.0, None)
                    .map_err(at("the fence's handle"))?,
            );
            (*s).fence = d.give(h.0).map_err(at("the fence"))?;
            d.fence = Some(fence);
            let vulkan = (*s).api == VULKAN;
            let (w, h, format) = if vulkan {
                d.draw = Some(super::super::pq::Pq::new(&dev, &gctx, want, light.white)?);
                ((*s).w, (*s).h, DXGI_FORMAT((*s).fmt as i32))
            } else {
                (want.width, want.height, format)
            };
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
                    as u32,
            };
            for i in 0..SLOTS {
                let mut t = None;
                dev.CreateTexture2D(&desc, None, Some(&mut t))
                    .map_err(at("a shared texture"))?;
                let t: ID3D11Texture2D = t.ok_or("no texture".to_string())?;
                let h = Owned(
                    t.cast::<IDXGIResource1>()
                        .and_then(|r| {
                            r.CreateSharedHandle(
                                None,
                                DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                                None,
                            )
                        })
                        .map_err(at("the texture's handle"))?,
                );
                (*s).tex[i] = d.give(h.0).map_err(at("a texture"))?;
                d.tex.push(t);
            }
            d.changed = (*s).changed.load(Ordering::Relaxed);
            (*s).state.store(READY, Ordering::Release);
            Ok(d)
        }
    }

    /// `h` as a handle of the game's.
    unsafe fn give(&self, h: HANDLE) -> windows::core::Result<u64> {
        let mut theirs = HANDLE::default();
        DuplicateHandle(
            GetCurrentProcess(),
            h,
            self.process.0,
            &mut theirs,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )?;
        Ok(theirs.0 as u64)
    }

    fn shared(&self) -> &Shared {
        self.section.shared()
    }

    /// The part another thread uses while this one waits for a picture.
    pub fn section(&self) -> Arc<Section> {
        self.section.clone()
    }

    /// Why the DLL stopped.
    fn trouble(&self) -> String {
        let s = self.shared();
        if s.err.load(Ordering::Relaxed) == CHANGED {
            return "the game's picture has another size now".into();
        }
        format!(
            "the DLL in the game: {:#010x} at line {}",
            s.err.load(Ordering::Relaxed),
            s.errline.load(Ordering::Relaxed)
        )
    }

    /// What the game draws with, whether its picture is HDR, and its size.
    pub fn game(&self) -> (u32, bool, (u32, u32)) {
        let s = self.shared();
        let f = DXGI_FORMAT(s.fmt as i32);
        let hdr = f == DXGI_FORMAT_R16G16B16A16_FLOAT
            || f == DXGI_FORMAT_R10G10B10A2_UNORM && s.screen_hdr != 0;
        (s.api, hdr, (s.w, s.h))
    }

    /// Whether the game's picture changed its size, format or device since the last call.
    pub fn changed(&mut self) -> bool {
        let now = self.shared().changed.load(Ordering::Relaxed);
        std::mem::replace(&mut self.changed, now) != now
    }

    /// The newest picture the game's GPU has finished, with the QPC time it was drawn at: waited for `within` at most.
    /// Not the time of its Present: a game that loads the GPU presents two or three pictures ahead of it, with Luch or
    /// without.
    /// None: none new. An error: the taking is over (the game ended, its device went away).
    pub fn next(&mut self, within: Duration) -> Result<Option<(ID3D11Texture2D, i64)>, String> {
        let until = Instant::now() + within;
        let mut waited = false;
        loop {
            let section = self.section.clone();
            let s = section.shared();
            if s.err.load(Ordering::Relaxed) != 0 {
                return Err(self.trouble());
            }
            let fence = self.fence.as_ref().ok_or("no fence")?;
            // SAFETY: COM and wait calls on objects of ours.
            let done = unsafe { fence.GetCompletedValue() };
            if done == u64::MAX {
                return Err("the GPU went away under the game".into());
            }
            let now = ticks();
            // Drawn since the last look: just now after a wait for it, at the earliest right after that look otherwise.
            let since = if waited { now } else { self.looked };
            for i in 0..SLOTS {
                let (n, present) = (s.slot[i].n, s.slot[i].present);
                if s.busy[i].load(Ordering::Acquire) != 0
                    && 2 * n as u64 <= done + 1
                    && self.drawn[i].0 != n
                {
                    self.drawn[i] = (n, since.max(present));
                }
            }
            self.looked = now;
            let mut best: Option<(usize, i64)> = None;
            for i in 0..SLOTS {
                if s.busy[i].load(Ordering::Acquire) == 0 || self.held == Some(i) {
                    continue;
                }
                let n = s.slot[i].n;
                if 2 * n as u64 > done {
                    continue;
                }
                // Of two finished ones the older is free again.
                match best {
                    Some((_, m)) if m > n => s.busy[i].store(0, Ordering::Release),
                    old => {
                        if let Some((j, _)) = old {
                            s.busy[j].store(0, Ordering::Release);
                        }
                        best = Some((i, n));
                    }
                }
            }
            if let Some((i, _)) = best {
                let drawn = self.drawn[i].1;
                if let Some(h) = self.held.replace(i) {
                    self.shared().busy[h].store(0, Ordering::Release);
                }
                let t = self.tex[i].clone();
                let t = match &mut self.draw {
                    Some(d) => {
                        let hdr = s.screen_hdr != 0;
                        let p = section.pointer.lock().unwrap_or_else(|p| p.into_inner());
                        d.draw(&t, hdr, p.as_ref().map(|(p, at)| (p, *at)))?
                    }
                    None => t,
                };
                let t = match &mut self.bridge {
                    Some(b) => b
                        .carry(&t)
                        .map_err(|e| format!("from the game's GPU: {e}"))?,
                    None => t,
                };
                return Ok(Some((t, drawn)));
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // SAFETY: as above.
                let gone = unsafe { WaitForSingleObject(self.process.0, 0) } == WAIT_OBJECT_0;
                return if gone {
                    Err("the game ended".into())
                } else {
                    Ok(None)
                };
            }
            // The next picture drawn by the game, or by us: the fence's next number (section.h).
            // SAFETY: as above; a leftover signal only makes one more turn.
            unsafe {
                fence
                    .SetEventOnCompletion(done + 1, self.event.0)
                    .map_err(|e| format!("the fence's event: {e}"))?;
                WaitForSingleObject(self.event.0, left.as_millis().max(1) as u32);
            }
            waited = true;
        }
    }

    /// For the log at the end.
    pub fn words(&self) -> String {
        let s = self.shared();
        let mut f = 0i64;
        // SAFETY: a local out-value.
        let _ = unsafe { windows::Win32::System::Performance::QueryPerformanceFrequency(&mut f) };
        let ms = |t: &AtomicI64| t.load(Ordering::Relaxed) as f64 * 1000.0 / f.max(1) as f64;
        let n = s.presents.load(Ordering::Relaxed).max(1);
        format!(
            "{} pictures of the game's {n}, {} times none free; {:.3} ms of the game's time a frame, {:.2} at most",
            s.taken.load(Ordering::Relaxed),
            s.nofree.load(Ordering::Relaxed),
            ms(&s.ticks) / n as f64,
            ms(&s.maxticks)
        )
    }
}

impl Drop for Direct {
    fn drop(&mut self) {
        if self.shared().state.load(Ordering::Acquire) != OUT {
            self.shared().state.store(STOP, Ordering::Release);
        }
        // Not waited for: the DLL has its own handles of all it uses, and lets go within a moment.
    }
}

fn ticks() -> i64 {
    let mut t = 0i64;
    // SAFETY: a local out-value.
    let _ = unsafe { windows::Win32::System::Performance::QueryPerformanceCounter(&mut t) };
    t
}

/// Where `luch_start` is in the DLL, from its start: read from our own mapping of the same file, none of it run.
fn d_export(path: &[u16]) -> Result<usize, String> {
    // SAFETY: a zero-ended path; the mapping is only asked for an export's address and let go of.
    unsafe {
        let m = LoadLibraryExW(
            windows::core::PCWSTR(path.as_ptr()),
            None,
            DONT_RESOLVE_DLL_REFERENCES,
        )
        .map_err(|e| format!("the DLL: {e}"))?;
        let at = GetProcAddress(m, s!("luch_start")).map(|f| f as usize - m.0 as usize);
        let _ = windows::Win32::Foundation::FreeLibrary(m);
        at.ok_or("the DLL has no luch_start".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// section.h says the same size: the DLL refuses another (luch_start), and this finds it before a game does.
    #[test]
    fn the_section_is_the_dlls() {
        let want: usize = env!("LUCH_SECTION").parse().unwrap();
        assert_eq!(std::mem::size_of::<Shared>(), want);
    }

    #[test]
    fn the_shaders_compile() {
        let s = shaders().unwrap();
        assert!(s.iter().map(Vec::len).sum::<usize>() <= CODE);
    }
}

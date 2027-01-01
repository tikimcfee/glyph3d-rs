//! Standalone zero-copy `IOSurface` surface producer example (macOS).
//!
//! Renders an animated gradient into a ring of three global `IOSurface`s and publishes each
//! with `SurfacePortClient::publish_iosurface_frame`; the compositor imports them through
//! `IOSurfaceLookup` as Metal textures, so no pixels cross the socket or the SHM ring.
//! (This producer fills the surfaces from the CPU for brevity; a real one renders into them
//! with Metal.) On other systems it prints why it cannot run and exits.
//!
//! Usage:
//!   cargo run -p glyph-port --example stage_iosurface_producer -- /path/to/surface.sock
//!   GLYPH_STAGE_SURFACE_SOCKET=/path/to/surface.sock cargo run -p glyph-port --example stage_iosurface_producer

use std::process::ExitCode;

#[cfg(target_os = "macos")]
fn main() -> ExitCode {
    macos::run()
}

#[cfg(not(target_os = "macos"))]
fn main() -> ExitCode {
    eprintln!(
        "stage_iosurface_producer: IOSurface zero-copy frames need macOS; \
         on Linux use stage_plasma_producer (SHM FrameRing) or a Wayland DMA-BUF client"
    );
    ExitCode::FAILURE
}

#[cfg(target_os = "macos")]
mod macos {
    use std::env;
    use std::ffi::c_void;
    use std::process::ExitCode;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use glyph_port::frame_ring::{SurfacePortClient, SurfacePortResponse};
    use glyph_port::{ContentKind, PixelFormat, SurfaceMeta};

    const WIDTH: u32 = 640;
    const HEIGHT: u32 = 400;
    const RING: usize = 3;
    const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
    /// `kCVPixelFormatType_32BGRA`.
    const PIXEL_FORMAT_BGRA: i32 = i32::from_be_bytes(*b"BGRA");
    const K_CF_NUMBER_SINT32_TYPE: isize = 3;

    static RUNNING: AtomicBool = AtomicBool::new(true);

    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFMutableDictionaryRef = *mut c_void;
    type IOSurfaceRef = *mut c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        static kCFBooleanTrue: CFTypeRef;
        fn CFDictionaryCreateMutable(
            allocator: CFTypeRef,
            capacity: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFMutableDictionaryRef;
        fn CFDictionarySetValue(dict: CFMutableDictionaryRef, key: CFTypeRef, value: CFTypeRef);
        fn CFNumberCreate(allocator: CFTypeRef, the_type: isize, value: *const c_void)
            -> CFTypeRef;
        fn CFRelease(cf: CFTypeRef);
    }

    #[link(name = "IOSurface", kind = "framework")]
    extern "C" {
        static kIOSurfaceWidth: CFStringRef;
        static kIOSurfaceHeight: CFStringRef;
        static kIOSurfaceBytesPerElement: CFStringRef;
        static kIOSurfaceBytesPerRow: CFStringRef;
        static kIOSurfacePixelFormat: CFStringRef;
        static kIOSurfaceIsGlobal: CFStringRef;
        fn IOSurfaceCreate(properties: CFMutableDictionaryRef) -> IOSurfaceRef;
        fn IOSurfaceGetID(buffer: IOSurfaceRef) -> u32;
        fn IOSurfaceLock(buffer: IOSurfaceRef, options: u32, seed: *mut u32) -> i32;
        fn IOSurfaceUnlock(buffer: IOSurfaceRef, options: u32, seed: *mut u32) -> i32;
        fn IOSurfaceGetBaseAddress(buffer: IOSurfaceRef) -> *mut c_void;
        fn IOSurfaceGetBytesPerRow(buffer: IOSurfaceRef) -> usize;
    }

    fn install_signal_handlers() {
        const SIGINT: i32 = 2;
        const SIGTERM: i32 = 15;
        extern "C" {
            fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
        }
        extern "C" fn on_signal(_sig: i32) {
            RUNNING.store(false, Ordering::SeqCst);
        }
        // SAFETY: `on_signal` only stores to an atomic, which is async-signal-safe.
        unsafe {
            let _ = signal(SIGINT, on_signal);
            let _ = signal(SIGTERM, on_signal);
        }
    }

    /// One owned global BGRA `IOSurface`, released on drop.
    struct Surface(IOSurfaceRef);

    impl Surface {
        fn new(width: u32, height: u32) -> Result<Self, String> {
            let number = |v: i32| {
                // SAFETY: `v` lives through the call; CFNumberCreate copies it.
                unsafe {
                    CFNumberCreate(
                        std::ptr::null(),
                        K_CF_NUMBER_SINT32_TYPE,
                        (&raw const v).cast(),
                    )
                }
            };
            // SAFETY: CoreFoundation/IOSurface calls with valid arguments; every object
            // created here is released before return (the dictionary retains what it holds).
            unsafe {
                let dict = CFDictionaryCreateMutable(
                    std::ptr::null(),
                    0,
                    &raw const kCFTypeDictionaryKeyCallBacks,
                    &raw const kCFTypeDictionaryValueCallBacks,
                );
                if dict.is_null() {
                    return Err("CFDictionaryCreateMutable failed".to_owned());
                }
                let values = [
                    (kIOSurfaceWidth, number(width as i32)),
                    (kIOSurfaceHeight, number(height as i32)),
                    (kIOSurfaceBytesPerElement, number(4)),
                    (kIOSurfaceBytesPerRow, number(width as i32 * 4)),
                    (kIOSurfacePixelFormat, number(PIXEL_FORMAT_BGRA)),
                ];
                for (key, value) in values {
                    if value.is_null() {
                        CFRelease(dict.cast_const());
                        return Err("CFNumberCreate failed".to_owned());
                    }
                    CFDictionarySetValue(dict, key, value);
                    CFRelease(value);
                }
                // Note: `kIOSurfaceIsGlobal` allows lookup via `IOSurfaceLookup(id)` across
                // processes on macOS; any local process can look up a global ID. Future M4
                // cross-process work will replace global IDs with Mach-port capability transfer.
                CFDictionarySetValue(dict, kIOSurfaceIsGlobal, kCFBooleanTrue);
                let surface = IOSurfaceCreate(dict);
                CFRelease(dict.cast_const());
                if surface.is_null() {
                    return Err("IOSurfaceCreate failed".to_owned());
                }
                Ok(Self(surface))
            }
        }

        fn id(&self) -> u32 {
            // SAFETY: `self.0` is a live IOSurface.
            unsafe { IOSurfaceGetID(self.0) }
        }

        /// Fill with an animated gradient (opaque BGRA) at time `t`.
        fn draw(&self, width: u32, height: u32, t: f32) -> Result<(), String> {
            // SAFETY: the surface is locked for writing while its base address is used, and
            // every write stays inside `height` rows of `bytes_per_row` bytes.
            unsafe {
                if IOSurfaceLock(self.0, 0, std::ptr::null_mut()) != 0 {
                    return Err("IOSurfaceLock failed".to_owned());
                }
                let base = IOSurfaceGetBaseAddress(self.0).cast::<u8>();
                let bpr = IOSurfaceGetBytesPerRow(self.0);
                if base.is_null() || bpr < width as usize * 4 {
                    IOSurfaceUnlock(self.0, 0, std::ptr::null_mut());
                    return Err(format!(
                        "IOSurface returned unusable buffer (null={}, bpr={bpr})",
                        base.is_null()
                    ));
                }
                for y in 0..height as usize {
                    let row = std::slice::from_raw_parts_mut(base.add(y * bpr), width as usize * 4);
                    let ny = y as f32 / height as f32;
                    for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let nx = x as f32 / width as f32;
                        let r = ((nx * 6.0 + t).sin() * 0.5 + 0.5) * 255.0;
                        let g = ((ny * 5.0 - t * 0.7).sin() * 0.5 + 0.5) * 255.0;
                        let b = (((nx + ny) * 4.0 + t * 1.3).cos() * 0.5 + 0.5) * 255.0;
                        px.copy_from_slice(&[b as u8, g as u8, r as u8, 255]);
                    }
                }
                IOSurfaceUnlock(self.0, 0, std::ptr::null_mut());
            }
            Ok(())
        }
    }

    impl Drop for Surface {
        fn drop(&mut self) {
            // SAFETY: `self.0` came from IOSurfaceCreate (+1) and is released once.
            unsafe { CFRelease(self.0.cast_const()) };
        }
    }

    fn resolve_socket_path() -> Result<String, String> {
        env::args()
            .nth(1)
            .filter(|a| !a.is_empty())
            .or_else(|| {
                env::var("GLYPH_STAGE_SURFACE_SOCKET")
                    .ok()
                    .filter(|p| !p.is_empty())
            })
            .ok_or_else(|| {
                "missing SurfacePort socket path: pass as argv[1] or set GLYPH_STAGE_SURFACE_SOCKET"
                    .to_owned()
            })
    }

    pub fn run() -> ExitCode {
        install_signal_handlers();
        let socket_path = match resolve_socket_path() {
            Ok(p) => p,
            Err(err) => {
                eprintln!("stage_iosurface_producer: {err}");
                return ExitCode::FAILURE;
            }
        };
        let surfaces: Vec<Surface> = match (0..RING).map(|_| Surface::new(WIDTH, HEIGHT)).collect()
        {
            Ok(s) => s,
            Err(err) => {
                eprintln!("stage_iosurface_producer: {err}");
                return ExitCode::FAILURE;
            }
        };
        let meta = SurfaceMeta {
            title: "IOSurface Producer".to_owned(),
            app_id: "glyph.example.iosurface".to_owned(),
            kind: ContentKind::ExternalTexture,
            ..SurfaceMeta::default()
        };
        // The SHM ring the handshake requires; GPU frames bypass it.
        let mut client = match SurfacePortClient::connect(
            &socket_path,
            meta,
            WIDTH,
            HEIGHT,
            PixelFormat::Bgra8,
            true,
        ) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("stage_iosurface_producer: connect {socket_path}: {err}");
                return ExitCode::FAILURE;
            }
        };
        eprintln!(
            "stage_iosurface_producer: surface {:?}, IOSurface ids {:?}",
            client.surface_id(),
            surfaces.iter().map(Surface::id).collect::<Vec<_>>()
        );

        let start = Instant::now();
        let mut pending_ack: Option<u64> = None;
        let mut next = 0usize;
        while RUNNING.load(Ordering::SeqCst) && !client.is_disconnected() {
            for msg in client.poll_responses() {
                match msg {
                    SurfacePortResponse::Configure { configure, .. } => {
                        // Fixed-size producer: acknowledge on the next frame; the compositor
                        // anchors the window to the configured size.
                        pending_ack = Some(configure.serial.0);
                    }
                    SurfacePortResponse::CloseRequested => RUNNING.store(false, Ordering::SeqCst),
                    SurfacePortResponse::Error { message } => {
                        eprintln!("stage_iosurface_producer: compositor error: {message}");
                    }
                    _ => {}
                }
            }
            let surface = &surfaces[next];
            next = (next + 1) % RING;
            if let Err(err) = surface.draw(WIDTH, HEIGHT, start.elapsed().as_secs_f32()) {
                eprintln!("stage_iosurface_producer: {err}");
                break;
            }
            if let Err(err) = client.publish_iosurface_frame(
                surface.id(),
                WIDTH,
                HEIGHT,
                PixelFormat::Bgra8,
                true,
                pending_ack.take(),
            ) {
                eprintln!("stage_iosurface_producer: {err}");
                break;
            }
            thread::sleep(FRAME_INTERVAL);
        }
        ExitCode::SUCCESS
    }
}

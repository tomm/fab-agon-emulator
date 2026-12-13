use host_hal::Frame;

pub trait VdpUart0Link {
    fn z80_uart0_is_cts(&self) -> bool;
    fn z80_send_to_vdp(&self, b: u8);
    fn z80_recv_from_vdp(&self) -> Option<u8>;
}

pub trait VdpTrait {
    fn vdp_start(&self, screen_mode: Option<u32>) -> std::thread::JoinHandle<()>;
    fn signal_vblank(&self);
    fn get_video_frame(&self) -> Frame;
    fn set_startup_screen_mode(&self, mode: u32);
    fn get_uart0_link(&self) -> Box<dyn VdpUart0Link + Send>;
    fn send_vkey_event(&self, vkey: u32, is_down: bool);
    fn send_ps2_event(&self, ps2scancode: u16, is_down: bool);
    fn send_mouse_event(&self, mouse_packet: &[u8; 4]);
    fn set_debug_logging(&self, state: bool);
    fn vdp_set_printer_file(&self, path: &str) -> bool;
    fn get_audio_samples(&self, out: &mut [u8]);
    fn dump_vdp_mem_stats(&self);
    fn vdp_shutdown(&self);
}

#[allow(non_snake_case)]
pub struct VdpInterface {
    vdp_setup: libloading::Symbol<'static, unsafe extern "C" fn() -> ()>,
    vdp_loop: libloading::Symbol<'static, unsafe extern "C" fn()>,
    signal_vblank: libloading::Symbol<'static, unsafe extern "C" fn() -> ()>,
    copyVgaFramebuffer: libloading::Symbol<
        'static,
        unsafe extern "C" fn(
            outWidth: *mut u32,
            outHeight: *mut u32,
            buffer: *mut u8,
            frameRateHz: *mut f32,
        ),
    >,
    set_startup_screen_mode: libloading::Symbol<'static, unsafe extern "C" fn(m: u32)>,
    z80_uart0_is_cts: libloading::Symbol<'static, unsafe extern "C" fn() -> bool>,
    z80_send_to_vdp: libloading::Symbol<'static, unsafe extern "C" fn(b: u8)>,
    z80_recv_from_vdp: libloading::Symbol<'static, unsafe extern "C" fn(out: *mut u8) -> bool>,
    sendVKeyEventToFabgl: libloading::Symbol<'static, unsafe extern "C" fn(vkey: u32, isDown: u8)>,
    sendPS2KbEventToFabgl:
        libloading::Symbol<'static, unsafe extern "C" fn(ps2scancode: u16, isDown: u8)>,
    sendHostMouseEventToFabgl:
        libloading::Symbol<'static, unsafe extern "C" fn(mouse_packet: *const u8)>,
    setVdpDebugLogging: libloading::Symbol<'static, unsafe extern "C" fn(state: bool) -> ()>,
    vdp_set_printer_file: libloading::Symbol<
        'static,
        unsafe extern "C" fn(path: *const std::os::raw::c_char) -> bool,
    >,
    getAudioSamples: libloading::Symbol<'static, unsafe extern "C" fn(out: *mut u8, length: u32)>,
    dump_vdp_mem_stats: libloading::Symbol<'static, unsafe extern "C" fn()>,
    vdp_shutdown: libloading::Symbol<'static, unsafe extern "C" fn()>,
}

impl VdpTrait for VdpInterface {
    fn vdp_start(&self, screen_mode: Option<u32>) -> std::thread::JoinHandle<()> {
        if let Some(screen_mode) = screen_mode {
            self.set_startup_screen_mode(screen_mode);
        }
        let _setup = self.vdp_setup.clone();
        let _loop = self.vdp_setup.clone();
        std::thread::Builder::new()
            .name("VDP".to_string())
            .spawn(move || unsafe {
                (*_setup)();
                (*_loop)();
            })
            .unwrap()
    }
    fn signal_vblank(&self) {
        unsafe {
            (*self.signal_vblank)();
        }
    }
    fn get_video_frame(&self) -> Frame {
        let mut vgabuf: Vec<u8> = Vec::with_capacity(1024 * 768 * 3);
        unsafe {
            vgabuf.set_len(1024 * 768 * 3);
        }
        let mut frame_rate_hz: f32 = 0.0;
        let mut w: u32 = 0;
        let mut h: u32 = 0;

        unsafe {
            (*self.copyVgaFramebuffer)(
                &mut w as *mut u32,
                &mut h as *mut u32,
                &mut vgabuf[0] as *mut u8,
                &mut frame_rate_hz as *mut f32,
            );
        }

        Frame {
            width: w as u16,
            height: h as u16,
            frame_period_us: 1e6 / (frame_rate_hz as f64),
            rgb888: vgabuf,
        }
    }
    fn set_startup_screen_mode(&self, mode: u32) {
        unsafe {
            (*self.set_startup_screen_mode)(mode);
        }
    }
    fn get_uart0_link(&self) -> Box<dyn VdpUart0Link + Send> {
        struct Uart0 {
            z80_uart0_is_cts: libloading::Symbol<'static, unsafe extern "C" fn() -> bool>,
            z80_send_to_vdp: libloading::Symbol<'static, unsafe extern "C" fn(b: u8)>,
            z80_recv_from_vdp:
                libloading::Symbol<'static, unsafe extern "C" fn(out: *mut u8) -> bool>,
        }

        impl VdpUart0Link for Uart0 {
            fn z80_uart0_is_cts(&self) -> bool {
                unsafe { (*self.z80_uart0_is_cts)() }
            }
            fn z80_send_to_vdp(&self, b: u8) {
                unsafe {
                    (*self.z80_send_to_vdp)(b);
                }
            }
            fn z80_recv_from_vdp(&self) -> Option<u8> {
                let mut val: u8 = 0;
                match unsafe { (*self.z80_recv_from_vdp)(&mut val as *mut u8) } {
                    true => Some(val),
                    false => None,
                }
            }
        }

        Box::new(Uart0 {
            z80_send_to_vdp: self.z80_send_to_vdp.clone(),
            z80_recv_from_vdp: self.z80_recv_from_vdp.clone(),
            z80_uart0_is_cts: self.z80_uart0_is_cts.clone(),
        })
    }
    fn send_vkey_event(&self, vkey: u32, is_down: bool) {
        unsafe {
            (*self.sendVKeyEventToFabgl)(vkey, if is_down { 1 } else { 0 });
        }
    }
    fn send_ps2_event(&self, ps2scancode: u16, is_down: bool) {
        unsafe {
            (*self.sendPS2KbEventToFabgl)(ps2scancode, if is_down { 1 } else { 0 });
        }
    }
    fn send_mouse_event(&self, mouse_packet: &[u8; 4]) {
        unsafe {
            (*self.sendHostMouseEventToFabgl)(mouse_packet as *const u8);
        }
    }
    fn set_debug_logging(&self, state: bool) {
        unsafe {
            (*self.setVdpDebugLogging)(state);
        }
    }
    fn vdp_set_printer_file(&self, path: &str) -> bool {
        match std::ffi::CString::new(path) {
            Ok(s) => unsafe { (*self.vdp_set_printer_file)(s.as_ptr()) },
            Err(_) => false,
        }
    }
    fn get_audio_samples(&self, out: &mut [u8]) {
        unsafe {
            (*self.getAudioSamples)(&mut out[0] as *mut u8, out.len() as u32);
        }
    }
    fn dump_vdp_mem_stats(&self) {
        unsafe {
            (*self.dump_vdp_mem_stats)();
        }
    }
    fn vdp_shutdown(&self) {
        unsafe {
            (*self.vdp_shutdown)();
        }
    }
}

impl VdpInterface {
    fn new(lib: &'static libloading::Library) -> Self {
        unsafe {
            return VdpInterface {
                vdp_setup: lib.get(b"vdp_setup").unwrap(),
                vdp_loop: lib.get(b"vdp_loop").unwrap(),
                signal_vblank: lib.get(b"signal_vblank").unwrap(),
                copyVgaFramebuffer: lib.get(b"copyVgaFramebuffer").unwrap(),
                z80_uart0_is_cts: lib.get(b"z80_uart0_is_cts").unwrap(),
                z80_send_to_vdp: lib.get(b"z80_send_to_vdp").unwrap(),
                z80_recv_from_vdp: lib.get(b"z80_recv_from_vdp").unwrap(),
                set_startup_screen_mode: lib.get(b"set_startup_screen_mode").unwrap(),
                sendVKeyEventToFabgl: lib.get(b"sendVKeyEventToFabgl").unwrap(),
                sendPS2KbEventToFabgl: lib.get(b"sendPS2KbEventToFabgl").unwrap(),
                sendHostMouseEventToFabgl: lib.get(b"sendHostMouseEventToFabgl").unwrap(),
                setVdpDebugLogging: lib.get(b"setVdpDebugLogging").unwrap(),
                vdp_set_printer_file: lib.get(b"vdp_set_printer_file").unwrap(),
                getAudioSamples: lib.get(b"getAudioSamples").unwrap(),
                dump_vdp_mem_stats: lib.get(b"dump_vdp_mem_stats").unwrap(),
                vdp_shutdown: lib.get(b"vdp_shutdown").unwrap(),
            };
        }
    }
}

pub fn init(firmware_paths: Vec<std::path::PathBuf>, verbose: bool) -> VdpInterface {
    assert!(unsafe { VDP_DLL == std::ptr::null() });

    if verbose {
        eprintln!("VDP firmware: {:?}", firmware_paths);
    }

    for p in &firmware_paths {
        match unsafe { libloading::Library::new(p) } {
            Ok(lib) => {
                unsafe {
                    VDP_DLL = Box::leak(Box::new(lib));
                }
                return VdpInterface::new(unsafe { VDP_DLL.as_ref() }.unwrap());
            }
            Err(e) => {
                eprintln!("Error loading VDP firmware: {:?}, {:?}", p, e);
            }
        }
    }
    println!("Fatal error: Could not find any VDP firmware.");
    std::process::exit(-1);
}

static mut VDP_DLL: *const libloading::Library = std::ptr::null();

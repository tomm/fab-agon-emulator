use agon_ez80_emulator::SerialLink;
use host_hal::Frame;
use host_hal::{
    HostAudio, HostHAL, HostHALConnector, KeyEvent, KeyboardState, MouseCommand, MouseReport,
};
use rusty_vdp::{boot_banner, debug_log, RustyVdp, VERSION};
use std::sync::mpsc::{Receiver, Sender};

pub trait VdpUart0Link {
    fn z80_uart0_is_cts(&self) -> bool;
    fn z80_send_to_vdp(&self, b: u8);
    fn z80_recv_from_vdp(&self) -> Option<u8>;
}

pub trait VdpTrait {
    fn signal_vblank(&self);
    fn get_video_frame(&self) -> Frame;
    fn set_startup_screen_mode(&self, mode: u32);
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
pub struct HostVdpInterface {
    pub frame_rx: Receiver<Frame>,
    pub key_tx: Sender<KeyEvent>,
    pub keyboard_rx: Receiver<KeyboardState>,
    pub mouse_tx: Sender<MouseReport>,
    pub mouse_rx: Receiver<MouseCommand>,
    pub audio: HostAudio,
    pub dbg_serial_tx: Sender<u8>,
}

impl VdpTrait for HostVdpInterface {
    fn signal_vblank(&self) {
        // XXX remove
    }
    fn get_video_frame(&self) -> Frame {
        self.frame_rx.recv().unwrap()
    }
    fn set_startup_screen_mode(&self, mode: u32) {
        // XXX todo
    }
    fn send_vkey_event(&self, vkey: u32, is_down: bool) {
        // XXX todo
    }
    fn send_ps2_event(&self, ps2scancode: u16, is_down: bool) {
        self.key_tx.send(host_hal::KeyEvent {
            scancode: ps2scancode,
            down: is_down,
        });
    }
    fn send_mouse_event(&self, mouse_packet: &[u8; 4]) {
        // TODO
    }
    fn set_debug_logging(&self, state: bool) {
        // TODO
    }
    fn vdp_set_printer_file(&self, path: &str) -> bool {
        true
        // TODO
        /*match std::ffi::CString::new(path) {
            Ok(s) => unsafe { (*self.vdp_set_printer_file)(s.as_ptr()) },
            Err(_) => false,
        }*/
    }
    fn get_audio_samples(&self, out: &mut [u8]) {
        // TODO
    }
    fn dump_vdp_mem_stats(&self) {
        // TODO
    }
    fn vdp_shutdown(&self) {
        // TODO
    }
}

impl HostVdpInterface {
    pub fn start() -> (Self, Box<dyn SerialLink + Send>) {
        let (hal, mut connector) = HostHAL::with_connector();
        let HostHALConnector {
            vdp_serial_tx,
            vdp_serial_rx,
            frame_rx,
            key_tx,
            keyboard_rx,
            mouse_tx,
            mouse_rx,
            audio,
            dbg_serial_tx,
            ..
        } = connector;
        let mut vdp = RustyVdp::with_hal(hal);
        vdp.boot();
        //let refresh_hz = self.vdp.mode().modeline.refresh_hz();
        std::thread::spawn(move || vdp.serve());

        struct HostHALSerialLink {
            sender: Sender<u8>,
            receiver: Receiver<u8>,
        }

        impl SerialLink for HostHALSerialLink {
            fn send(&mut self, byte: u8) {
                self.sender.send(byte).unwrap();
            }
            fn recv(&mut self) -> Option<u8> {
                self.receiver.try_recv().ok()
            }
            fn read_clear_to_send(&mut self) -> bool {
                // XXX TODO
                true
            }
        }

        (
            HostVdpInterface {
                frame_rx,
                key_tx,
                keyboard_rx,
                mouse_tx,
                mouse_rx,
                audio,
                dbg_serial_tx,
            },
            Box::new(HostHALSerialLink {
                sender: vdp_serial_tx,
                receiver: vdp_serial_rx,
            }),
        )
    }
}

use agon_ez80_emulator::SerialLink;
use crossbeam_channel::{Receiver, Sender};
use vdp::host_hal::{
    Frame, HostAudio, HostHAL, HostHALConnector, KeyEvent, KeyboardState, MouseCommand, MouseReport,
};
use vdp::rusty_vdp::RustyVdp;

// How many items in VDP uart0 buffer before it sets !CTS
const VDP_UART0_CTS_MAX: usize = 64;

pub trait VdpInterface {
    fn signal_vblank(&self);
    fn get_video_frame(&self) -> Frame;
    fn set_startup_screen_mode(&self, mode: u32);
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

impl VdpInterface for HostVdpInterface {
    fn signal_vblank(&self) {
        // XXX remove
    }
    fn get_video_frame(&self) -> Frame {
        self.frame_rx.recv().unwrap()
    }
    fn set_startup_screen_mode(&self, mode: u32) {
        // XXX todo
    }
    fn send_ps2_event(&self, ps2scancode: u16, is_down: bool) {
        self.key_tx.send(KeyEvent {
            scancode: ps2scancode,
            down: is_down,
        }).unwrap();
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
        let (hal, connector) = HostHAL::with_connector();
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
                // Drops bytes if ez80 continues to send when VDP buffer is full
                if self.sender.len() < VDP_UART0_CTS_MAX*2 {
                    self.sender.send(byte).unwrap();
                }
            }
            fn recv(&mut self) -> Option<u8> {
                self.receiver.try_recv().ok()
            }
            fn read_clear_to_send(&mut self) -> bool {
                return self.sender.len() < VDP_UART0_CTS_MAX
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

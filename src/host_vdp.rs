use crate::vdp_interface::{Frame, VdpInterface};
use agon_ez80_emulator::SerialLink;
use crossbeam_channel::{Receiver, Sender};
use vdp::host_hal::{
    Frame as HostHalFrame, HostAudio, HostHAL, HostHALConnector, KeyEvent, KeyboardState,
    MouseCommand, MouseReport,
};
use vdp::rusty_vdp::RustyVdp;

#[allow(non_snake_case)]
pub struct HostVdp {
    pub frame_rx: Receiver<HostHalFrame>,
    pub key_tx: Sender<KeyEvent>,
    pub keyboard_rx: Receiver<KeyboardState>,
    pub mouse_tx: Sender<MouseReport>,
    pub mouse_rx: Receiver<MouseCommand>,
    pub audio: HostAudio,
    pub dbg_serial_tx: Sender<u8>,
    pub dbg_serial_rx: Receiver<u8>,
}

impl VdpInterface for HostVdp {
    fn get_video_frame(&self) -> Frame {
        let HostHalFrame {
            width,
            height,
            frame_period_us,
            rgb888,
        } = self.frame_rx.recv().unwrap();
        Frame {
            width,
            height,
            frame_period_us,
            rgb888,
        }
    }
    fn set_startup_screen_mode(&self, _mode: u32) {
        // XXX todo
    }
    fn send_ps2_event(&self, ps2scancode: u16, is_down: bool) {
        self.key_tx
            .send(KeyEvent {
                scancode: ps2scancode,
                down: is_down,
            })
            .unwrap();
    }
    fn send_mouse_event(&self, dx: i16, dy: i16, dz: i8, buttons: u8) {
        let _ = self.mouse_tx.send(MouseReport {
            dx,
            dy,
            dz,
            buttons,
        });
    }
    fn get_dbg_serial_byte(&self) -> Option<u8> {
        self.dbg_serial_rx.try_recv().ok()
    }
    fn get_audio_samples(&self, len: usize) -> Vec<u8> {
        self.audio.read(len)
    }
}

impl HostVdp {
    pub fn start() -> (Box<dyn VdpInterface>, Box<dyn SerialLink + Send>) {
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
            dbg_serial_rx,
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
                if self.sender.len() < crate::vdp_interface::VDP_UART0_CTS_MAX * 2 {
                    self.sender.send(byte).unwrap();
                }
            }
            fn recv(&mut self) -> Option<u8> {
                self.receiver.try_recv().ok()
            }
            fn read_clear_to_send(&mut self) -> bool {
                return self.sender.len() < crate::vdp_interface::VDP_UART0_CTS_MAX;
            }
        }

        (
            Box::new(HostVdp {
                frame_rx,
                key_tx,
                keyboard_rx,
                mouse_tx,
                mouse_rx,
                audio,
                dbg_serial_tx,
                dbg_serial_rx,
            }),
            Box::new(HostHALSerialLink {
                sender: vdp_serial_tx,
                receiver: vdp_serial_rx,
            }),
        )
    }
}

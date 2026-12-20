use crate::vdp_interface::{Frame, VdpInterface};
use agon_ez80_emulator::SerialLink;
use crossbeam_channel::{Receiver, Sender};
use rusty_vdp::host_hal::{Frame as HostHalFrame, HostHAL, HostHALConnector, KeyEvent, MouseReport};
use rusty_vdp::vdp_core::RustyVdp;

#[allow(non_snake_case)]
pub struct HostVdp {
    connector: HostHALConnector,
    /*
    pub frame_rx: Receiver<HostHalFrame>,
    pub key_tx: Sender<KeyEvent>,
    pub keyboard_rx: Receiver<KeyboardState>,
    pub mouse_tx: Sender<MouseReport>,
    pub mouse_rx: Receiver<MouseCommand>,
    pub audio: HostAudio,
    pub dbg_serial_tx: Sender<u8>,
    pub dbg_serial_rx: Receiver<u8>,
               */
}

impl VdpInterface for HostVdp {
    fn hard_reset(&self) {
        if !self
            .connector
            .reset_vdp(std::time::Duration::from_millis(1000))
        {
            eprintln!("Error: Failed to reset the Rusty VDP (HostHAL)");
        }
    }
    fn get_video_frame(&self) -> Frame {
        let HostHalFrame {
            width,
            height,
            frame_period_us,
            rgb888,
        } = self.connector.frame_rx.recv().unwrap();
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
        self.connector
            .key_tx
            .send(KeyEvent {
                scancode: ps2scancode,
                down: is_down,
            })
            .unwrap();
    }
    fn send_mouse_event(&self, dx: i16, dy: i16, dz: i8, buttons: u8) {
        let _ = self.connector.mouse_tx.send(MouseReport {
            dx,
            dy,
            dz,
            buttons,
        });
    }
    fn get_dbg_serial_byte(&self) -> Option<u8> {
        self.connector.dbg_serial_rx.try_recv().ok()
    }
    fn get_audio_samples(&self, len: usize) -> Vec<u8> {
        self.connector.audio.read(len)
    }
}

impl HostVdp {
    pub fn start() -> (Box<dyn VdpInterface>, Box<dyn SerialLink + Send>) {
        let (hal, connector) = HostHAL::with_connector();
        let vdp = RustyVdp::with_hal(hal);
        std::thread::spawn(move || rusty_vdp::host_hal::run(vdp));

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

        let vdp_serial_tx = connector.vdp_serial_tx.clone();
        let vdp_serial_rx = connector.vdp_serial_rx.clone();

        (
            Box::new(HostVdp { connector }),
            Box::new(HostHALSerialLink {
                sender: vdp_serial_tx,
                receiver: vdp_serial_rx,
            }),
        )
    }
}

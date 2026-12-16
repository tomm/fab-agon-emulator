use crate::vdp_interface::{Frame, VdpInterface};
use agon_ez80_emulator::SerialLink;
use crossbeam_channel::Receiver;
use reflexe::agon::connector::{
    start, KeyEvent, MouseReport, Reflexe, ReflexeConfig, ReflexeConnector, SerialSender,
};
use reflexe::jit::JitConfig;

pub struct ReflexeVdp {
    _vdp: Reflexe,
    connector: ReflexeConnector,
}

impl VdpInterface for ReflexeVdp {
    fn get_video_frame(&self) -> Frame {
        let f = self.connector.frame_rx.recv().unwrap();
        Frame {
            width: f.width,
            height: f.height,
            frame_period_us: f.frame_period_us,
            rgb888: f.rgb888,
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

impl ReflexeVdp {
    pub fn start(
        vdp_firmware: &std::path::PathBuf,
    ) -> (Box<dyn VdpInterface>, Box<dyn SerialLink + Send>) {
        /*
        let config = Config {
            firmware: "firmware.bin".as_bytes().into(),
            initial_sp: 0,
            entry_override: 0,
        };
        let mut options = Options::default();
        let mut vdp = Vdp::new(&config, options).unwrap();

        vdp.session.enable_jit(&JitConfig::from_env()).unwrap();
        */
        let mut jit_config = JitConfig::default();
        jit_config.opt_level = reflexe::jit::OptLevel::None;

        let engine = reflexe::agon::connector::Engine::Jit(jit_config);
        //let engine = reflexe::agon::connector::Engine::Interpreter;

        let config = ReflexeConfig::new_with_engine(vdp_firmware, engine);

        let (vdp, connector) = start(config).unwrap();

        let sender = connector.vdp_serial_tx.clone();
        let rec = connector.vdp_serial_rx.clone();

        struct ReflexeSerialLink {
            sender: SerialSender,
            receiver: Receiver<u8>,
        }

        impl SerialLink for ReflexeSerialLink {
            fn send(&mut self, byte: u8) {
                // Drops bytes if ez80 continues to send when VDP buffer is full
                self.sender.send(byte).unwrap();
            }
            fn recv(&mut self) -> Option<u8> {
                self.receiver.try_recv().ok()
            }
            fn read_clear_to_send(&mut self) -> bool {
                // TODO
                true
            }
        }
        (
            Box::new(ReflexeVdp {
                _vdp: vdp,
                connector,
            }),
            Box::new(ReflexeSerialLink {
                sender,
                receiver: rec,
            }),
        )
    }
}

use agon_ez80_emulator::SerialLink;

pub struct DummySerialLink {
    pub name: String,
}

impl SerialLink for DummySerialLink {
    fn send(&mut self, byte: u8) {
        println!("{}_send: 0x{:02x}", self.name, byte);
    }
    fn recv(&mut self) -> Option<u8> {
        None
    }
    fn read_clear_to_send(&mut self) -> bool {
        true
    }
}

pub struct Ez80ToVdpSerialLink {
    pub uart0: Box<dyn crate::vdp_interface::VdpUart0Link>,
}

impl SerialLink for Ez80ToVdpSerialLink {
    fn send(&mut self, byte: u8) {
        self.uart0.z80_send_to_vdp(byte);
    }
    fn recv(&mut self) -> Option<u8> {
        self.uart0.z80_recv_from_vdp()
    }
    fn read_clear_to_send(&mut self) -> bool {
        self.uart0.z80_uart0_is_cts()
    }
}

pub struct Ez80ToHostSerialLink {
    port: Box<dyn serialport::SerialPort>,
}

impl Ez80ToHostSerialLink {
    pub fn try_open(device: &str, baud: u32) -> Option<Self> {
        match serialport::new(device, baud).open() {
            Ok(port) => Some(Ez80ToHostSerialLink { port }),
            Err(e) => {
                println!("Failed to open device {}: {}", device, e);
                None
            }
        }
    }
}

impl SerialLink for Ez80ToHostSerialLink {
    fn send(&mut self, byte: u8) {
        if self.port.write(&[byte]).is_err() {
            println!("Error writing to {:?}", self.port);
        }
    }
    fn recv(&mut self) -> Option<u8> {
        match self.port.bytes_to_read() {
            Ok(n) => {
                if n > 0 {
                    let mut buf: [u8; 1] = [0];
                    if self.port.read_exact(&mut buf).is_ok() {
                        Some(buf[0])
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            Err(_) => None,
        }
    }
    fn read_clear_to_send(&mut self) -> bool {
        self.port.read_clear_to_send().unwrap_or(false)
    }
}

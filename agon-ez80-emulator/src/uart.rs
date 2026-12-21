const FCTL_FIFOEN: u8 = 0x1;
const IER_RIE: u8 = 0x01;
const IER_TIE: u8 = 0x02;
const IIR_NO_PENDING: u8 = 0x01;
const IIR_RX_DATA_READY: u8 = 0x04;
const IIR_TX_EMPTY: u8 = 0x02;
const IIR_FIFO_ENABLED: u8 = 0xC0;

pub trait SerialLink {
    fn send(&mut self, byte: u8);
    fn recv(&mut self) -> Option<u8>;
    fn read_clear_to_send(&mut self) -> bool;

    /// Called with the number of eZ80 clock cycles elapsed since the last
    /// call, so that links can model time (timeouts, delays) in emulated time.
    fn tick(&mut self, _cycles: i32) {}
}

const FIFO_LEN: usize = 16;

pub enum RxMode {
    /// A received byte waits in the link until the eZ80 has read the previous
    /// one, so nothing is ever lost. Each byte takes `slowdown` times as long
    /// as a byte at the line rate.
    Lossless { slowdown: i32 },
    /// Bytes arrive at the line rate whether or not the eZ80 reads them, as on
    /// real hardware. They wait in the RX FIFO (one byte when the FIFO is
    /// disabled), and arriving bytes are lost while it is full.
    LineRate,
}

pub struct Uart {
    link: Box<dyn SerialLink + Send>,
    rx_mode: RxMode,
    rx_fifo: std::collections::VecDeque<u8>,
    // received data was lost since the line status register was last read
    rx_overrun: bool,

    /* number of clock cycles before a byte can be sent again */
    transmit_cooldown: i32,
    receive_cooldown: i32,

    // interrupt enable register
    pub ier: u8,
    // FIFO control register
    fctl: u8,
    // Line control register
    pub lctl: u8, // lctl & 0x80 enables access to baud rate generator
    // registers where rbr/thr and ier are normally accessed
    pub brg_div: u16,
    // scratch pad register
    pub spr: u8,

    tx_fifo: Vec<u8>,
}

impl Uart {
    pub fn new(link: Box<dyn SerialLink + Send>, rx_mode: RxMode) -> Self {
        Uart {
            link,
            rx_mode,
            rx_fifo: std::collections::VecDeque::new(),
            rx_overrun: false,
            transmit_cooldown: 0,
            receive_cooldown: 0,
            tx_fifo: vec![],
            ier: 0,
            fctl: 0,
            lctl: 0,
            brg_div: 2,
            spr: 0,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.rx_fifo.clear();
        self.rx_overrun = false;
        self.transmit_cooldown = 0;
        self.receive_cooldown = 0;
        self.ier = 0;
        self.fctl = 0;
        self.lctl = 0;
        self.brg_div = 2;
        self.spr = 0;
        self.tx_fifo.clear();
    }

    pub fn apply_ticks(&mut self, cycles: i32) {
        self.link.tick(cycles);

        self.transmit_cooldown = i32::max(0, self.transmit_cooldown - cycles);
        if self.transmit_cooldown == 0 {
            if !self.tx_fifo.is_empty() {
                let val = self.tx_fifo.remove(0);
                // actually send
                self.link.send(val);
                self.transmit_cooldown += self.brg_div as i32 * 16 * 10; /* 10 = 8bits data, 1 start bit, 1 stop bit, 0 parity bits */
            }
        }
        self.receive_cooldown = i32::max(0, self.receive_cooldown - cycles);
        if self.receive_cooldown == 0 {
            /* 10 = 8bits data, 1 start bit, 1 stop bit, 0 parity bits */
            let byte_time = self.brg_div as i32 * 16 * 10;

            match self.rx_mode {
                RxMode::Lossless { slowdown } => {
                    if self.rx_fifo.is_empty() {
                        self.rx_fifo.extend(self.link.recv());
                    }
                    if !self.rx_fifo.is_empty() {
                        self.receive_cooldown += byte_time * slowdown;
                    }
                }
                RxMode::LineRate => {
                    if let Some(byte) = self.link.recv() {
                        if self.rx_fifo.len() < self.rx_fifo_capacity() {
                            self.rx_fifo.push_back(byte);
                        } else {
                            self.rx_overrun = true;
                        }
                        self.receive_cooldown += byte_time;
                    }
                }
            }
        }
    }

    fn rx_fifo_capacity(&self) -> usize {
        if self.fctl & FCTL_FIFOEN != 0 {
            FIFO_LEN
        } else {
            1
        }
    }

    pub fn send_byte(&mut self, value: u8) {
        if (self.tx_fifo.len() < FIFO_LEN && self.fctl & FCTL_FIFOEN != 0)
            || (self.tx_fifo.is_empty() && self.fctl & FCTL_FIFOEN == 0)
        {
            self.tx_fifo.push(value);
        } else {
            // drop the data. the ez80 was pushing data too fast
        }
    }

    pub fn receive_byte(&mut self) -> u8 {
        self.rx_fifo.pop_front().unwrap_or(0)
    }

    pub fn rx_byte_ready(&self) -> bool {
        !self.rx_fifo.is_empty()
    }

    /** line status register */
    pub fn read_lsr(&mut self) -> u8 {
        // 0x01 = DR (data ready: ie can receive)
        (if self.rx_byte_ready() { 1 } else { 0 }) |
        // 0x02 = OE (overrun error), cleared by reading LSR
        (if std::mem::take(&mut self.rx_overrun) { 2 } else { 0 }) |
        // 0x20 = TRHE (fifo / transmit  holding register empty)
        (if self.tx_fifo.is_empty() { 0x20 } else { 0 }) |
        // 0x40 = TEMT (fifo / transmit holding register empty & transmitter idle)
        (if self.tx_fifo.is_empty() && self.transmit_cooldown == 0 { 0x40 } else { 0 })
    }

    pub fn write_fctl(&mut self, val: u8) {
        self.fctl = val;
    }

    pub fn read_modem_status_register(&mut self) -> u8 {
        if self.link.read_clear_to_send() {
            0x10
        } else {
            0
        }
    }

    /*
    pub fn get_baud_rate(&self) -> u32 {
        18_432_000 / (self.brg_div as u32 * 16)
    }
    */

    pub fn is_access_brg_registers(&self) -> bool {
        self.lctl & 0x80 != 0
    }

    pub fn is_rx_interrupt_enabled(&self) -> bool {
        self.ier & IER_RIE != 0
    }

    pub fn is_interrupt_due(&self) -> bool {
        (self.is_rx_interrupt_enabled() && self.rx_byte_ready())
            || (self.ier & IER_TIE != 0 && self.tx_fifo.is_empty())
    }

    pub fn read_iir(&self) -> u8 {
        let fifo_status = if self.fctl & FCTL_FIFOEN != 0 {
            IIR_FIFO_ENABLED
        } else {
            0
        };
        let cause = if self.is_rx_interrupt_enabled() && self.rx_byte_ready() {
            IIR_RX_DATA_READY
        } else if self.ier & IER_TIE != 0 && self.tx_fifo.is_empty() {
            IIR_TX_EMPTY
        } else {
            IIR_NO_PENDING
        };
        fifo_status | cause
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct LinkState {
        rx: VecDeque<u8>,
        tx: Vec<u8>,
        ticks: i64,
    }

    struct TestLink(Arc<Mutex<LinkState>>);

    impl SerialLink for TestLink {
        fn send(&mut self, byte: u8) {
            self.0.lock().unwrap().tx.push(byte);
        }

        fn recv(&mut self) -> Option<u8> {
            self.0.lock().unwrap().rx.pop_front()
        }

        fn read_clear_to_send(&mut self) -> bool {
            true
        }

        fn tick(&mut self, cycles: i32) {
            self.0.lock().unwrap().ticks += cycles as i64;
        }
    }

    fn test_uart() -> (Uart, Arc<Mutex<LinkState>>) {
        let state = Arc::new(Mutex::new(LinkState::default()));
        let uart = Uart::new(
            Box::new(TestLink(state.clone())),
            RxMode::Lossless { slowdown: 1 },
        );
        (uart, state)
    }

    #[test]
    fn iir_reports_no_pending_and_preserves_ier() {
        let (mut uart, _) = test_uart();
        uart.write_fctl(FCTL_FIFOEN);
        uart.ier = IER_RIE;

        assert_eq!(uart.read_iir(), IIR_FIFO_ENABLED | IIR_NO_PENDING);
        assert_eq!(uart.ier, IER_RIE);
        assert!(!uart.is_interrupt_due());
    }

    #[test]
    fn tx_empty_interrupt_repeats_after_fifo_drains_without_clearing_tie() {
        let (mut uart, state) = test_uart();
        uart.write_fctl(FCTL_FIFOEN);
        uart.ier = IER_TIE;

        assert_eq!(uart.read_iir(), IIR_FIFO_ENABLED | IIR_TX_EMPTY);
        assert_eq!(uart.ier, IER_TIE);
        uart.send_byte(b'X');
        assert!(!uart.is_interrupt_due());
        assert_eq!(uart.read_iir(), IIR_FIFO_ENABLED | IIR_NO_PENDING);

        uart.apply_ticks(1);
        assert_eq!(state.lock().unwrap().tx, b"X");
        assert_eq!(uart.read_iir(), IIR_FIFO_ENABLED | IIR_TX_EMPTY);
        assert_eq!(uart.ier, IER_TIE);
        assert!(uart.is_interrupt_due());
    }

    #[test]
    fn rx_interrupt_requires_data_and_preserves_rie() {
        let (mut uart, state) = test_uart();
        uart.write_fctl(FCTL_FIFOEN);
        uart.ier = IER_RIE;
        state.lock().unwrap().rx.push_back(b'R');

        assert!(!uart.is_interrupt_due());
        uart.apply_ticks(1);
        assert_eq!(uart.read_iir(), IIR_FIFO_ENABLED | IIR_RX_DATA_READY);
        assert_eq!(uart.receive_byte(), b'R');
        assert_eq!(uart.read_iir(), IIR_FIFO_ENABLED | IIR_NO_PENDING);
        assert_eq!(uart.ier, IER_RIE);
    }

    #[test]
    fn link_is_ticked_with_elapsed_cycles() {
        let (mut uart, state) = test_uart();
        uart.apply_ticks(100);
        uart.apply_ticks(23);
        assert_eq!(state.lock().unwrap().ticks, 123);
    }

    fn cycles_until_second_byte(rx_slowdown: i32) -> i32 {
        let state = Arc::new(Mutex::new(LinkState::default()));
        let mut uart = Uart::new(
            Box::new(TestLink(state.clone())),
            RxMode::Lossless {
                slowdown: rx_slowdown,
            },
        );
        state.lock().unwrap().rx.extend(b"ab");

        uart.apply_ticks(1);
        assert_eq!(uart.receive_byte(), b'a');

        let mut cycles = 0;
        while !uart.rx_byte_ready() {
            uart.apply_ticks(1);
            cycles += 1;
        }
        cycles
    }

    #[test]
    fn rx_byte_time_scales_with_rx_slowdown() {
        // brg_div defaults to 2: 2 * 16 * 10 cycles per byte
        assert_eq!(cycles_until_second_byte(1), 320);
        assert_eq!(cycles_until_second_byte(4), 1280);
    }

    #[test]
    fn line_rate_rx_fills_fifo_and_drops_overflow() {
        let state = Arc::new(Mutex::new(LinkState::default()));
        let mut uart = Uart::new(Box::new(TestLink(state.clone())), RxMode::LineRate);
        uart.write_fctl(FCTL_FIFOEN);
        state.lock().unwrap().rx.extend(0..20u8);

        // all 20 bytes arrive at the line rate (320 cycles each), unread
        for _ in 0..20 * 320 {
            uart.apply_ticks(1);
        }
        assert!(state.lock().unwrap().rx.is_empty());

        assert_eq!(uart.read_lsr() & 0x03, 0x03);
        assert_eq!(uart.read_lsr() & 0x03, 0x01);

        let received: Vec<u8> =
            std::iter::from_fn(|| uart.rx_byte_ready().then(|| uart.receive_byte())).collect();
        assert_eq!(received, (0..16u8).collect::<Vec<u8>>());
    }

    #[test]
    fn line_rate_rx_without_fifo_holds_one_byte() {
        let state = Arc::new(Mutex::new(LinkState::default()));
        let mut uart = Uart::new(Box::new(TestLink(state.clone())), RxMode::LineRate);
        state.lock().unwrap().rx.extend(b"abc");

        for _ in 0..3 * 320 {
            uart.apply_ticks(1);
        }
        assert_eq!(uart.receive_byte(), b'a');
        assert!(!uart.rx_byte_ready());
    }
}

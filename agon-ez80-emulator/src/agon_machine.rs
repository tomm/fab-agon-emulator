use crate::{debugger, f92_watchdog, gpio, gpio_video, i2c, mos, prt_timer, spi_sdcard, uart};
use chrono::{Datelike, Timelike};
use ez80::*;
use rand::Rng;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;

const ROM_SIZE: usize = 0x20000; // 128 KiB flash
const ONCHIP_RAM_SIZE: u32 = 0x2000; // 8KiB
const F92_RESET_HOLD_CYCLES: i32 = 257;

pub enum RamInit {
    Zero,
    Random,
}

pub struct AgonMachine {
    mem_external: Vec<u8>,                        // 512k external RAM
    mem_rom: [u8; ROM_SIZE],                      // 128K ROM
    mem_internal: [u8; ONCHIP_RAM_SIZE as usize], // 8K SRAM on the EZ80F92
    uart0: uart::Uart,
    uart1: uart::Uart,
    i2c: i2c::I2c,
    spi_sdcard: spi_sdcard::SpiSdcard,
    // map from MOS fatfs FIL struct ptr to rust File handle
    open_files: HashMap<u32, std::fs::File>,
    open_dirs: HashMap<u32, std::fs::ReadDir>,
    enable_hostfs: bool,
    debug_hostfs: bool,
    mos_map: mos::MosMap,
    hostfs_root_dir: std::path::PathBuf,
    mos_current_dir: MosPath,
    paused: Arc<std::sync::atomic::AtomicBool>,
    soft_reset: Arc<std::sync::atomic::AtomicBool>,
    emulator_shutdown: Arc<std::sync::atomic::AtomicBool>,
    exit_status: Arc<std::sync::atomic::AtomicI32>,
    clockspeed_hz: u64,
    prt_timers: [prt_timer::PrtTimer; 6],
    watchdog: f92_watchdog::Watchdog,
    // The point, in cycle_counter's frame, up to which the watchdog has been
    // advanced. It is only settled on watchdog I/O and expiry: each batch
    // shifts it back instead, so it goes negative while the watchdog idles.
    watchdog_settled: i64,
    // Watchdog::deadline(), in cycle_counter's frame. Refresh it whenever
    // the watchdog changes state other than by advancing.
    watchdog_deadline: i64,
    // Batched cycles that precede a reset; peripherals do not see them.
    cycles_before_peripheral_resume: i32,
    gpios: Arc<gpio::GpioSet>,
    ram_init: RamInit,
    mos_bin: std::path::PathBuf,
    // CPU cycles elapsed before evaluating pending interrupts
    // and applying ticks to hardware (PRTs, uarts)
    interrupt_precision: i32,

    // memory map config
    onchip_mem_enable: bool,
    onchip_mem_segment: u8,
    flash_addr_u: u8,
    cs0_lbr: u8,
    cs0_ubr: u8,
    flash_waitstates: u8,

    gpio_vga: gpio_video::GpioVga,

    // last_pc and mem_out_of_bounds are used by the debugger
    pub last_pc: u32,
    pub mem_out_of_bounds: std::cell::Cell<Option<u32>>, // address
    pub io_unhandled: std::cell::Cell<Option<u16>>,      // address
    pub cycle_counter: std::cell::Cell<i32>,
    pub total_cycles_elapsed: u64,
    pub total_cycles_elapsed_benchmark: u64,
}

// a path relative to the hostfs_root_dir
pub struct MosPath(std::path::PathBuf);

impl Machine for AgonMachine {
    #[inline]
    fn use_cycles(&self, cycles: i32) {
        self.cycle_counter
            .set(self.cycle_counter.get().wrapping_add(cycles));
    }

    /// Called by the CPU core when it takes a reset signalled with
    /// Cpu::signal_reset(), before fetching from address 0.
    fn handle_reset(&mut self) {
        // The F92 holds its internal reset for 257 system clocks before the
        // first fetch. Those clocks pass for the scheduler and the watchdog,
        // but the reset peripherals do not see them, nor any batched clocks
        // from before the reset.
        self.use_cycles(F92_RESET_HOLD_CYCLES);
        self.cycles_before_peripheral_resume = self.cycle_counter.get();
        self.prt_timers = std::array::from_fn(|_| prt_timer::PrtTimer::new());
        self.gpios.reset();
        self.gpio_vga = gpio_video::GpioVga::new(self.gpio_vga.tx_gpio_vga_frame.clone());
        self.uart0.reset();
        self.uart1.reset();
        self.i2c.reset();
        self.spi_sdcard.reset_bus();
        self.onchip_mem_enable = true;
        self.onchip_mem_segment = 0xff;
        self.flash_addr_u = 0;
        self.cs0_lbr = 0;
        self.cs0_ubr = 0xff;
        self.flash_waitstates = 4;
        self.open_files.clear();
        self.open_dirs.clear();
        self.mos_current_dir.0.clear();
    }

    fn peek(&self, address: u32) -> u8 {
        if let Some(onchip_ram_addr) = self.get_internal_ram_address(address) {
            self.use_cycles(1);
            self.mem_internal[onchip_ram_addr as usize]
        } else if let Some(rom_addr) = self.get_rom_address(address) {
            self.use_cycles(1 + self.flash_waitstates as i32);
            self.mem_rom[rom_addr as usize]
        } else if let Some(ram_addr) = self.get_external_ram_address(address) {
            self.use_cycles(1);
            self.mem_external[ram_addr as usize]
        } else {
            self.use_cycles(1);
            self.mem_out_of_bounds.set(Some(address));
            0xf5
        }
    }

    fn poke(&mut self, address: u32, value: u8) {
        self.use_cycles(1);

        if let Some(onchip_ram_addr) = self.get_internal_ram_address(address) {
            self.mem_internal[onchip_ram_addr as usize] = value;
        } else if let Some(ram_addr) = self.get_external_ram_address(address) {
            self.mem_external[ram_addr as usize] = value;
        } else {
            self.mem_out_of_bounds.set(Some(address));
        }
    }

    fn port_in(&mut self, address: u16) -> u8 {
        //println!("IN(0x{:x})", address);
        self.use_cycles(1);
        match address {
            0x80 => self.prt_timers[0].read_ctl(),
            0x81 => self.prt_timers[0].read_counter_low(),
            0x82 => self.prt_timers[0].read_counter_high(),

            0x83 => self.prt_timers[1].read_ctl(),
            0x84 => self.prt_timers[1].read_counter_low(),
            0x85 => self.prt_timers[1].read_counter_high(),

            0x86 => self.prt_timers[2].read_ctl(),
            0x87 => self.prt_timers[2].read_counter_low(),
            0x88 => self.prt_timers[2].read_counter_high(),

            0x89 => self.prt_timers[3].read_ctl(),
            0x8a => self.prt_timers[3].read_counter_low(),
            0x8b => self.prt_timers[3].read_counter_high(),

            0x8c => self.prt_timers[4].read_ctl(),
            0x8d => self.prt_timers[4].read_counter_low(),
            0x8e => self.prt_timers[4].read_counter_high(),

            0x8f => self.prt_timers[5].read_ctl(),
            0x90 => self.prt_timers[5].read_counter_low(),
            0x91 => self.prt_timers[5].read_counter_high(),
            f92_watchdog::CONTROL => {
                self.settle_watchdog();
                self.refresh_watchdog_deadline();
                self.watchdog.read_control()
            }
            f92_watchdog::RELOAD => {
                self.settle_watchdog();
                self.refresh_watchdog_deadline();
                0 // Write-only register.
            }

            0x9a => self.gpios.b.get_dr(),
            0x9b => self.gpios.b.get_ddr(),
            0x9c => self.gpios.b.get_alt1(),
            0x9d => self.gpios.b.get_alt2(),

            0x9e => {
                /* set bit 3 of gpio if uart1 is NOT CTS */
                let uart1_cts = if self.uart1.read_modem_status_register() & 0x10 != 0 {
                    0
                } else {
                    8
                };
                self.gpios.c.get_dr() | uart1_cts
            }
            0x9f => self.gpios.c.get_ddr(),
            0xa0 => self.gpios.c.get_alt1(),
            0xa1 => self.gpios.c.get_alt2(),

            0xa2 => {
                /* set bit 3 of gpio if uart0 is NOT CTS */
                let uart0_cts = if self.uart0.read_modem_status_register() & 0x10 != 0 {
                    0
                } else {
                    8
                };
                self.gpios.d.get_dr() | uart0_cts
            }
            0xa3 => self.gpios.d.get_ddr(),
            0xa4 => self.gpios.d.get_alt1(),
            0xa5 => self.gpios.d.get_alt2(),

            0xb4 => {
                if self.onchip_mem_enable {
                    0x80
                } else {
                    0
                }
            }

            0xb5 => self.onchip_mem_segment,

            0xba => {
                // SPI control register
                //println!("Read SPI_CTL");
                self.spi_sdcard.get_spi_control_register()
            }

            0xbb => {
                // SPI status register
                //println!("Read SPI_SR");
                self.spi_sdcard.get_spi_status_register()
            }

            0xbc => {
                // SPI receive buffer register
                //println!("Read SPI_RBR");
                self.spi_sdcard.send_byte().unwrap_or(0xff)
            }

            0xc0 => {
                if self.uart0.is_access_brg_registers() {
                    self.uart0.brg_div as u8
                } else {
                    self.uart0.receive_byte()
                }
            }
            0xc1 => {
                if self.uart0.is_access_brg_registers() {
                    (self.uart0.brg_div >> 8) as u8
                } else {
                    self.uart0.ier
                }
            }
            0xc2 => self.uart0.read_iir(), // UART0_IIR
            0xc3 => self.uart0.lctl,
            0xc5 => self.uart0.read_lsr(),
            0xc6 => self.uart0.read_modem_status_register(),
            0xc7 => self.uart0.spr,

            // i2c
            0xcb => self.i2c.get_ctl(),
            0xcc => self.i2c.get_sr(),

            /* uart1 is kindof useless in the emulator, but ... */
            0xd0 => {
                if self.uart1.is_access_brg_registers() {
                    self.uart1.brg_div as u8
                } else {
                    self.uart1.receive_byte()
                }
            }
            0xd1 => {
                if self.uart1.is_access_brg_registers() {
                    (self.uart1.brg_div >> 8) as u8
                } else {
                    self.uart1.ier
                }
            }
            0xd2 => self.uart1.read_iir(), // UART1_IIR
            0xd3 => self.uart1.lctl,
            0xd5 => self.uart1.read_lsr(),
            0xd6 => self.uart1.read_modem_status_register(),
            0xd7 => self.uart1.spr,

            0xf7 => self.flash_addr_u,

            _ => {
                //println!("IN({:02X})", address);
                0
            }
        }
    }

    fn port_out(&mut self, address: u16, value: u8) {
        //println!("OUT(0x{:x}) = 0x{:x}", address, value);
        self.use_cycles(1);

        fn is_gpio_configured_for_vga(gpios: &gpio::GpioSet) -> bool {
            // If gpio d pins 6 & 7 are configured for output,
            // and all gpio c is configured for output,
            // then it looks like GPIO video out
            gpios.d.get_ddr() & 0xc0 == 0
                && gpios.d.get_alt1() & 0xc0 == 0
                && gpios.d.get_alt2() & 0xc0 == 0
                && gpios.c.get_ddr() == 0
                && gpios.c.get_alt1() == 0
                && gpios.c.get_alt2() == 0
        }

        match address {
            // Real ez80f92 peripherals
            0x80 => self.prt_timers[0].write_ctl(value),
            0x81 => self.prt_timers[0].write_reload_low(value),
            0x82 => self.prt_timers[0].write_reload_high(value),

            0x83 => self.prt_timers[1].write_ctl(value),
            0x84 => self.prt_timers[1].write_reload_low(value),
            0x85 => self.prt_timers[1].write_reload_high(value),

            0x86 => self.prt_timers[2].write_ctl(value),
            0x87 => self.prt_timers[2].write_reload_low(value),
            0x88 => self.prt_timers[2].write_reload_high(value),

            0x89 => self.prt_timers[3].write_ctl(value),
            0x8a => self.prt_timers[3].write_reload_low(value),
            0x8b => self.prt_timers[3].write_reload_high(value),

            0x8c => self.prt_timers[4].write_ctl(value),
            0x8d => self.prt_timers[4].write_reload_low(value),
            0x8e => self.prt_timers[4].write_reload_high(value),

            0x8f => self.prt_timers[5].write_ctl(value),
            0x90 => self.prt_timers[5].write_reload_low(value),
            0x91 => self.prt_timers[5].write_reload_high(value),
            f92_watchdog::CONTROL => {
                self.settle_watchdog();
                self.watchdog.write_control(value);
                self.refresh_watchdog_deadline();
            }
            f92_watchdog::RELOAD => {
                self.settle_watchdog();
                self.watchdog.write_reload(value);
                self.refresh_watchdog_deadline();
            }

            0x9a => {
                self.gpios.b.set_dr(value);
                self.gpios.b.update();
            }
            0x9b => {
                self.gpios.b.set_ddr(value);
                self.gpios.b.update();
            }
            0x9c => {
                self.gpios.b.set_alt1(value);
                self.gpios.b.update();
            }
            0x9d => {
                self.gpios.b.set_alt2(value);
                self.gpios.b.update();
            }

            0x9e => {
                if is_gpio_configured_for_vga(&self.gpios) {
                    self.gpio_vga.handle_gpioc_write(
                        self.total_cycles_elapsed + self.cycle_counter.get() as u64,
                        self.gpios.c.get_dr(),
                        value,
                    );
                    // Avoid full set_dr/update, as it's really slow
                    // and we're setting pixel values tens of thousands
                    // of times per frame.
                    self.gpios.c.raw_set_io_level(value);
                } else {
                    self.gpios.c.set_dr(value);
                    self.gpios.c.update();
                }
            }
            0x9f => {
                self.gpios.c.set_ddr(value);
                self.gpios.c.update();
            }
            0xa0 => {
                self.gpios.c.set_alt1(value);
                self.gpios.c.update();
            }
            0xa1 => {
                self.gpios.c.set_alt2(value);
                self.gpios.c.update();
            }

            0xa2 => {
                // Detect GPIO VGA config
                if is_gpio_configured_for_vga(&self.gpios) {
                    self.gpio_vga.handle_gpiod_write(
                        self.total_cycles_elapsed + self.cycle_counter.get() as u64,
                        self.gpios.d.get_dr(),
                        value,
                    );
                    if self.gpio_vga.img.is_some() {
                        // if we have video sync on GPIOs, switch to
                        // high-precision interrupts (permanently)
                        self.interrupt_precision = 1;
                    }
                }
                self.gpios.d.set_dr(value);
                self.gpios.d.update();
            }
            0xa3 => {
                self.gpios.d.set_ddr(value);
                self.gpios.d.update();
            }
            0xa4 => {
                self.gpios.d.set_alt1(value);
                self.gpios.d.update();
            }
            0xa5 => {
                self.gpios.d.set_alt2(value);
                self.gpios.d.update();
            }

            // chip selects
            0xa8 => self.cs0_lbr = value,
            0xa9 => self.cs0_ubr = value,
            0xaa => {} // CS0_CTL
            0xab => {} // CS1_LBR
            0xac => {} // CS1_UBR
            0xad => {} // CS1_CTL
            0xae => {} // CS2_LBR
            0xaf => {} // CS2_UBR
            0xb0 => {} // CS2_CTL
            0xb1 => {} // CS3_LBR
            0xb2 => {} // CS3_UBR
            0xb3 => {} // CS3_CTL

            0xb4 => {
                self.onchip_mem_enable = value & 0x80 != 0;
            }

            0xb5 => {
                self.onchip_mem_segment = value;
            }

            0xba => {
                // SPI control register
                //println!("Write SPI_CTL with 0x{:x}", value);
            }

            0xbb => {
                // SPI status register
                //println!("Write SPI_SR with 0x{:x}", value);
            }

            0xbc => {
                // SPI transmit shift register
                //println!("Write SPI_TSR with 0x{:x}", value);
                self.spi_sdcard.recv_byte(value)
            }

            /* UART0_REG_THR - send data to VDP */
            0xc0 => {
                if self.uart0.is_access_brg_registers() {
                    self.uart0.brg_div &= 0xff00;
                    self.uart0.brg_div |= value as u16;
                } else {
                    self.uart0.send_byte(value);
                }
            }
            0xc1 => {
                if self.uart0.is_access_brg_registers() {
                    self.uart0.brg_div &= 0xff;
                    self.uart0.brg_div |= (value as u16) << 8;
                } else {
                    //println!("setting uart ier: 0x{:x}", value);
                    self.uart0.ier = value;
                }
            }
            0xc2 => self.uart0.write_fctl(value),
            0xc3 => self.uart0.lctl = value,
            0xc7 => self.uart0.spr = value,

            // i2c
            0xcb => self.i2c.set_ctl(value),
            0xcc => {} // can't set status register
            0xcd => self.i2c.reset(),

            /* uart1 is kindof useless in the emulator, but ... */
            0xd0 => {
                if self.uart1.is_access_brg_registers() {
                    self.uart1.brg_div &= 0xff00;
                    self.uart1.brg_div |= value as u16;
                } else {
                    self.uart1.send_byte(value);
                }
            }
            0xd1 => {
                if self.uart1.is_access_brg_registers() {
                    self.uart1.brg_div &= 0xff;
                    self.uart1.brg_div |= (value as u16) << 8;
                } else {
                    //println!("setting uart ier: 0x{:x}", value);
                    self.uart1.ier = value;
                }
            }
            0xd2 => self.uart1.write_fctl(value),
            0xd3 => self.uart1.lctl = value,
            0xd7 => self.uart1.spr = value,

            0xf7 => self.flash_addr_u = value,
            0xf8 => self.flash_waitstates = value >> 5,

            _ => {
                //println!("OUT(${:02X}) = ${:x}", address, value);
                // Emulator special functions, mapped in IO space
                // Discard high byte of address, so we can use `out (n),a`
                // for debugging
                if address & 0xff == 0 {
                    println!(
                        "Emulator shutdown triggered by writing 0x{:x} IO 0x0",
                        value
                    );
                    self.exit_status
                        .store(value as i32, std::sync::atomic::Ordering::Relaxed);
                    self.emulator_shutdown
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                } else if address & 0xff == 0x30 {
                    // Echo ascii value to host stdout
                    print!("{}", value as char);
                } else if address & 0xff == 0x40 {
                    self.total_cycles_elapsed_benchmark = self.total_cycles_elapsed;
                } else if address & 0xf0 == 0x40 {
                    println!(
                        "Debug OUT(0x{:x}): {} CPU cycles elapsed since last OUT(0x40)",
                        address & 0xff,
                        self.total_cycles_elapsed
                            .wrapping_sub(self.total_cycles_elapsed_benchmark)
                    );
                } else {
                    // the debugger will handle some of these
                    self.io_unhandled.set(Some(address));
                }
            }
        }
    }
}

pub struct AgonMachineConfig {
    pub uart0_link: Box<dyn uart::SerialLink>,
    pub uart1_link: Box<dyn uart::SerialLink>,
    pub soft_reset: Arc<std::sync::atomic::AtomicBool>,
    pub emulator_shutdown: Arc<std::sync::atomic::AtomicBool>,
    pub exit_status: Arc<std::sync::atomic::AtomicI32>,
    pub paused: Arc<std::sync::atomic::AtomicBool>,
    pub clockspeed_hz: u64,
    pub ram_init: RamInit,
    pub mos_bin: std::path::PathBuf,
    pub gpios: Arc<gpio::GpioSet>,
    pub tx_gpio_vga_frame: std::sync::mpsc::Sender<gpio_video::GpioVgaFrame>,
    pub interrupt_precision: i32,
    pub external_ram_size: u32,
}

impl AgonMachine {
    pub fn new(config: AgonMachineConfig) -> Self {
        // external ram size must be power of two
        assert!(config.external_ram_size == config.external_ram_size.next_power_of_two());
        AgonMachine {
            mem_rom: [0; ROM_SIZE],
            mem_external: vec![0u8; config.external_ram_size as usize],
            mem_internal: [0; ONCHIP_RAM_SIZE as usize],
            uart0: uart::Uart::new(config.uart0_link),
            uart1: uart::Uart::new(config.uart1_link),
            i2c: i2c::I2c::new(),
            spi_sdcard: spi_sdcard::SpiSdcard::new(),
            open_files: HashMap::new(),
            open_dirs: HashMap::new(),
            enable_hostfs: true,
            debug_hostfs: false,
            mos_map: mos::MosMap::default(),
            hostfs_root_dir: std::env::current_dir().unwrap(),
            mos_current_dir: MosPath(std::path::PathBuf::new()),
            soft_reset: config.soft_reset,
            emulator_shutdown: config.emulator_shutdown,
            exit_status: config.exit_status,
            clockspeed_hz: config.clockspeed_hz,
            prt_timers: [
                prt_timer::PrtTimer::new(),
                prt_timer::PrtTimer::new(),
                prt_timer::PrtTimer::new(),
                prt_timer::PrtTimer::new(),
                prt_timer::PrtTimer::new(),
                prt_timer::PrtTimer::new(),
            ],
            watchdog: f92_watchdog::Watchdog::default(),
            watchdog_settled: 0,
            watchdog_deadline: i64::MAX,
            cycles_before_peripheral_resume: 0,
            gpios: config.gpios,
            gpio_vga: gpio_video::GpioVga::new(config.tx_gpio_vga_frame),
            ram_init: config.ram_init,
            last_pc: 0,
            mem_out_of_bounds: std::cell::Cell::new(None),
            io_unhandled: std::cell::Cell::new(None),
            cycle_counter: std::cell::Cell::new(0),
            total_cycles_elapsed: 0,
            total_cycles_elapsed_benchmark: 0,
            paused: config.paused,
            mos_bin: config.mos_bin,
            onchip_mem_enable: true,
            onchip_mem_segment: 0xff,
            flash_addr_u: 0,
            cs0_lbr: 0,
            cs0_ubr: 0xff,
            flash_waitstates: 4,
            interrupt_precision: config.interrupt_precision,
        }
    }

    fn _peek32(&self, address: u32) -> u32 {
        self.peek(address) as u32
            + ((self.peek(address.wrapping_add(1)) as u32) << 8)
            + ((self.peek(address.wrapping_add(2)) as u32) << 16)
            + ((self.peek(address.wrapping_add(3)) as u32) << 24)
    }

    fn _poke32(&mut self, address: u32, value: u32) {
        self.poke(address, value as u8);
        self.poke(address.wrapping_add(1), (value >> 8) as u8);
        self.poke(address.wrapping_add(2), (value >> 16) as u8);
        self.poke(address.wrapping_add(3), (value >> 24) as u8);
    }

    pub fn set_paused(&self, state: bool) {
        self.paused
            .store(state, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[inline]
    fn get_rom_address(&self, address: u32) -> Option<u32> {
        let a: u32 = address.wrapping_sub((self.flash_addr_u as u32) << 16);
        if a < ROM_SIZE as u32 {
            Some(a)
        } else {
            None
        }
    }

    #[inline]
    fn get_internal_ram_address(&self, address: u32) -> Option<u32> {
        if !self.onchip_mem_enable {
            return None;
        };
        let offset = address.wrapping_sub(((self.onchip_mem_segment as u32) << 16) + 0xe000);
        if offset < ONCHIP_RAM_SIZE {
            Some(offset)
        } else {
            None
        }
    }

    #[inline]
    fn get_external_ram_address(&self, address: u32) -> Option<u32> {
        let segment = address >> 16;
        if segment >= self.cs0_lbr as u32 && segment <= self.cs0_ubr as u32 {
            // Note that self.mem_external.len() must be power-of-two.
            // On real Agon hardware, CPU address lines ADDR0..ADDR18 connect directly
            // to external SRAM address pins without offset subtraction.
            // CS0_LBR and CS0_UBR gate chip select /CE, but do not translate bus addresses.
            Some(address & (self.mem_external.len() as u32 - 1))
        } else {
            None
        }
    }

    pub fn set_sdcard_directory(&mut self, path: std::path::PathBuf) {
        self.hostfs_root_dir = path;
    }

    pub fn set_sdcard_image(&mut self, file: Option<std::fs::File>) {
        self.enable_hostfs = file.is_none();
        self.spi_sdcard.set_image_file(file);
    }

    fn load_mos(&mut self) {
        let code = match std::fs::read(&self.mos_bin) {
            Ok(data) => data,
            Err(e) => {
                eprintln!("Error opening {}: {:?}", self.mos_bin.display(), e);
                std::process::exit(-1);
            }
        };

        for (i, e) in code.iter().enumerate() {
            self.mem_rom[i] = *e;
        }

        // First try to find a rom descriptor table to locate MOS FatFS
        if let Some(map) = mos::MosMap::from_rom_descriptor_table(&self.mem_rom) {
            self.mos_map = map;
            return;
        }

        // Next try to use a map file
        let mos_map = self.mos_bin.with_extension("map");
        match crate::symbol_map::read_zds_map_file(mos_map.to_str().unwrap()) {
            Ok(map) => match mos::MosMap::from_symbol_map(map) {
                Ok(mos_map) => {
                    self.mos_map = mos_map;
                }
                Err(e) => {
                    println!(
                        "Error reading {}. hostfs integration disabled: {}",
                        mos_map.display(),
                        e
                    );
                    self.enable_hostfs = false;
                }
            },
            Err(e) => {
                println!(
                    "Error reading {}. hostfs integration disabled: {}",
                    mos_map.display(),
                    e
                );
                self.enable_hostfs = false;
            }
        }
    }

    fn hostfs_mos_f_getlabel(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let mut buf = self._peek24(cpu.state.sp() + 6);
        let label = "hostfs";
        for b in label.bytes() {
            self.poke(buf, b);
            buf += 1;
        }
        self.poke(buf, 0);

        // success
        cpu.state.reg.set24(Reg16::HL, 0); // success

        let mut env = Environment::new(&mut cpu.state, self);
        env.subroutine_return();
    }

    fn hostfs_mos_f_getcwd(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let mut buf = self._peek24(cpu.state.sp() + 3);
        let cwd = self.mos_current_dir.0.clone();
        self.poke(buf, 47); // leading slash
        buf += 1;
        for b in cwd.to_str().unwrap_or("").bytes() {
            self.poke(buf, b);
            buf += 1;
        }
        self.poke(buf, 0);

        // success
        cpu.state.reg.set24(Reg16::HL, 0); // success

        let mut env = Environment::new(&mut cpu.state, self);
        env.subroutine_return();
    }

    fn hostfs_mos_f_close(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let fptr = self._peek24(cpu.state.sp() + 3);

        if self.debug_hostfs {
            eprintln!("f_close(${:x})", fptr);
        }

        // closes on Drop
        self.open_files.remove(&fptr);

        // success
        cpu.state.reg.set24(Reg16::HL, 0);

        Environment::new(&mut cpu.state, self).subroutine_return();
    }

    fn hostfs_mos_f_gets(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let buf = self._peek24(cpu.state.sp() + 3);
        let max_len = self._peek24(cpu.state.sp() + 6);
        let fptr = self._peek24(cpu.state.sp() + 9);

        if self.debug_hostfs {
            eprintln!(
                "f_gets(buf: ${:x}, len: ${:x}, fptr: ${:x})",
                buf, max_len, fptr
            );
        }

        let fresult = 'outer: {
            if let Some(mut f) = self.open_files.get(&fptr) {
                let mut line = vec![];
                let mut host_buf = vec![0; 1];
                for _ in 0..max_len {
                    let n_read = match f.read(host_buf.as_mut_slice()) {
                        Ok(n_read) => n_read,
                        Err(_) => break 'outer mos::FR_DISK_ERR,
                    };

                    if n_read == 0 {
                        break; // EOF - break out of loop, but ensure position is updated
                    }
                    line.push(host_buf[0]);

                    if host_buf[0] == 10 || host_buf[0] == 0 {
                        break;
                    }
                }
                // no f.tell()...
                let fpos = match f.stream_position() {
                    Ok(n) => n,
                    Err(_) => break 'outer mos::FR_DISK_ERR,
                };

                // save file position to FIL.fptr U32
                self._poke32(fptr + mos::FIL_MEMBER_FPTR, fpos as u32);
                let mut buf2 = buf;
                for b in line {
                    self.poke(buf2, b);
                    buf2 += 1;
                }
                self.poke(buf2, 0);

                mos::FR_OK
            } else {
                mos::FR_DISK_ERR
            }
        };
        if fresult == mos::FR_OK {
            cpu.state.reg.set24(Reg16::HL, buf);
        } else {
            cpu.state.reg.set24(Reg16::HL, 0);
        }
        let mut env = Environment::new(&mut cpu.state, self);
        env.subroutine_return();
    }

    fn hostfs_mos_f_putc(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let ch = self._peek24(cpu.state.sp() + 3);
        let fptr = self._peek24(cpu.state.sp() + 6);

        if self.debug_hostfs {
            eprintln!("f_putc(fptr: ${:x}, ch: ${:x})", fptr, ch);
        }

        let fresult = 'outer: {
            if let Some(mut f) = self.open_files.get(&fptr) {
                if f.write(&[ch as u8]).is_err() {
                    break 'outer mos::FR_DISK_ERR;
                }

                // no f.tell()...
                let fpos = match f.seek(SeekFrom::Current(0)) {
                    Ok(n) => n,
                    Err(_) => break 'outer mos::FR_DISK_ERR,
                };
                // save file position to FIL.fptr
                self._poke32(fptr + mos::FIL_MEMBER_FPTR, fpos as u32);

                mos::FR_OK
            } else {
                mos::FR_DISK_ERR
            }
        };

        cpu.state.reg.set24(Reg16::HL, fresult);
        let mut env = Environment::new(&mut cpu.state, self);
        env.subroutine_return();
    }

    fn hostfs_mos_f_write(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let fptr = self._peek24(cpu.state.sp() + 3);
        let buf = self._peek24(cpu.state.sp() + 6);
        let num = self._peek24(cpu.state.sp() + 9);
        let num_written_ptr = self._peek24(cpu.state.sp() + 12);

        if self.debug_hostfs {
            eprintln!(
                "f_write(${:x}, ${:x}, {}, ${:x})",
                fptr, buf, num, num_written_ptr
            );
        }

        let fresult = 'outer: {
            if let Some(mut f) = self.open_files.get(&fptr) {
                for i in 0..num {
                    let byte = self.peek(buf + i);
                    if f.write(&[byte]).is_err() {
                        break 'outer mos::FR_DISK_ERR;
                    }
                }

                // no f.tell()...
                let fpos = match f.seek(SeekFrom::Current(0)) {
                    Ok(n) => n,
                    Err(_) => break 'outer mos::FR_DISK_ERR,
                };
                // save file position to FIL.fptr
                self._poke32(fptr + mos::FIL_MEMBER_FPTR, fpos as u32);

                // inform caller that all bytes were written
                self._poke24(num_written_ptr, num);

                mos::FR_OK
            } else {
                mos::FR_DISK_ERR
            }
        };

        cpu.state.reg.set24(Reg16::HL, fresult);
        let mut env = Environment::new(&mut cpu.state, self);
        env.subroutine_return();
    }

    fn hostfs_mos_f_read(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let fptr = self._peek24(cpu.state.sp() + 3);
        let mut buf = self._peek24(cpu.state.sp() + 6);
        let len = self._peek24(cpu.state.sp() + 9);
        let bytes_read_ptr = self._peek24(cpu.state.sp() + 12);

        if self.debug_hostfs {
            eprintln!(
                "f_read(fptr: ${:x}, buf: ${:x}, len: ${:x}, out_bytesRead: ${:x})",
                fptr, buf, len, bytes_read_ptr
            );
        }

        let fresult = 'outer: {
            if let Some(mut f) = self.open_files.get(&fptr) {
                let mut host_buf: Vec<u8> = vec![0; len as usize];
                if let Ok(num_bytes_read) = f.read(host_buf.as_mut_slice()) {
                    // no f.tell()...
                    let fpos = match f.seek(SeekFrom::Current(0)) {
                        Ok(fpos) => fpos,
                        Err(_) => break 'outer mos::FR_DISK_ERR,
                    };
                    // copy to agon ram
                    for b in host_buf {
                        self.poke(buf, b);
                        buf += 1;
                    }
                    // save file position to FIL.fptr
                    self._poke32(fptr + mos::FIL_MEMBER_FPTR, fpos as u32);
                    // save num bytes read
                    self._poke24(bytes_read_ptr, num_bytes_read as u32);

                    mos::FR_OK
                } else {
                    mos::FR_DISK_ERR
                }
            } else {
                mos::FR_DISK_ERR
            }
        };

        cpu.state.reg.set24(Reg16::HL, fresult);
        let mut env = Environment::new(&mut cpu.state, self);
        env.subroutine_return();
    }

    fn hostfs_mos_f_closedir(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let dir_ptr = self._peek24(cpu.state.sp() + 3);
        // closes on Drop
        self.open_dirs.remove(&dir_ptr);

        // success
        cpu.state.reg.set24(Reg16::HL, 0); // success

        let mut env = Environment::new(&mut cpu.state, self);
        env.subroutine_return();
    }

    fn hostfs_set_filinfo_from_metadata(
        &mut self,
        z80_filinfo_ptr: u32,
        path: &std::path::PathBuf,
        metadata: &std::fs::Metadata,
    ) {
        // XXX to_str can fail if not utf-8
        // write file name
        z80_mem_tools::memcpy_to_z80(
            self,
            z80_filinfo_ptr + mos::FILINFO_MEMBER_FNAME_256BYTES,
            path.file_name().unwrap().to_str().unwrap().as_bytes(),
        );

        // write file length (U32)
        self._poke24(
            z80_filinfo_ptr + mos::FILINFO_MEMBER_FSIZE_U32,
            metadata.len() as u32,
        );
        self.poke(
            z80_filinfo_ptr + mos::FILINFO_MEMBER_FSIZE_U32 + 3,
            (metadata.len() >> 24) as u8,
        );

        // is directory?
        if metadata.is_dir() {
            self.poke(
                z80_filinfo_ptr + mos::FILINFO_MEMBER_FATTRIB_U8,
                0x10, /* AM_DIR */
            );
        }

        // set fdate, ftime
        let mut fil_date = 0u16;
        let mut fil_time = 0u16;

        let raw_mtime = filetime::FileTime::from_last_modification_time(&metadata);
        if let Some(utc_mtime) = chrono::DateTime::from_timestamp(raw_mtime.unix_seconds(), 0) {
            let local_mtime = utc_mtime.with_timezone(&chrono::Local::now().timezone());
            fil_date |= ((local_mtime.year() - 1980) << 9) as u16;
            fil_date |= ((local_mtime.month()) << 5) as u16;
            fil_date |= local_mtime.day() as u16;
            fil_time |= (local_mtime.hour() << 11) as u16;
            fil_time |= (local_mtime.minute() << 5) as u16;
            fil_time |= local_mtime.second() as u16;
        }

        self.poke(
            z80_filinfo_ptr + mos::FILINFO_MEMBER_FDATE_U16,
            fil_date as u8,
        );
        self.poke(
            z80_filinfo_ptr + mos::FILINFO_MEMBER_FDATE_U16 + 1,
            (fil_date >> 8) as u8,
        );
        self.poke(
            z80_filinfo_ptr + mos::FILINFO_MEMBER_FTIME_U16,
            fil_time as u8,
        );
        self.poke(
            z80_filinfo_ptr + mos::FILINFO_MEMBER_FTIME_U16 + 1,
            (fil_time >> 8) as u8,
        );
    }

    fn hostfs_mos_f_readdir(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let dir_ptr = self._peek24(cpu.state.sp() + 3);
        let file_info_ptr = self._peek24(cpu.state.sp() + 6);

        // clear the FILINFO struct
        z80_mem_tools::memset(self, file_info_ptr, 0, mos::SIZEOF_MOS_FILINFO_STRUCT);

        match self.open_dirs.get_mut(&dir_ptr) {
            Some(dir) => {
                match dir.next() {
                    Some(Ok(dir_entry)) => {
                        let path = dir_entry.path();
                        if let Ok(metadata) = std::fs::metadata(&path) {
                            self.hostfs_set_filinfo_from_metadata(file_info_ptr, &path, &metadata);

                            // success
                            cpu.state.reg.set24(Reg16::HL, 0);
                        } else {
                            // hm. why might std::fs::metadata fail?
                            z80_mem_tools::memcpy_to_z80(
                                self,
                                file_info_ptr + mos::FILINFO_MEMBER_FNAME_256BYTES,
                                "<error reading file metadata>".as_bytes(),
                            );
                            cpu.state.reg.set24(Reg16::HL, 0);
                        }
                    }
                    Some(Err(_)) => {
                        cpu.state.reg.set24(Reg16::HL, 1); // error
                    }
                    None => {
                        // directory has been read to the end.
                        // do nothing, since FILINFO.fname[0] == 0 indicates to MOS that
                        // the directory end has been reached

                        // success
                        cpu.state.reg.set24(Reg16::HL, 0);
                    }
                }
            }
            None => {
                cpu.state.reg.set24(Reg16::HL, 1); // error
            }
        }

        Environment::new(&mut cpu.state, self).subroutine_return();
    }

    fn hostfs_mos_f_mkdir(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let dir_name = mos::get_mos_path_string(self, self._peek24(cpu.state.sp() + 3));

        if self.debug_hostfs {
            eprintln!("f_mkdir(\"{}\")", dir_name);
        }

        match std::fs::create_dir(self.host_path_from_mos_path_join(&dir_name)) {
            Ok(_) => {
                // success
                cpu.state.reg.set24(Reg16::HL, 0);
            }
            Err(e) => {
                // error
                match e.kind() {
                    std::io::ErrorKind::AlreadyExists => {
                        // directory already exists - we return "access denied"
                        cpu.state.reg.set24(Reg16::HL, 8);
                    }
                    std::io::ErrorKind::NotFound => {
                        // parent directory does not exist
                        cpu.state.reg.set24(Reg16::HL, 5);
                    }
                    _ => {
                        // eprintln!("Error creating directory: {:?}", e);
                        cpu.state.reg.set24(Reg16::HL, 1);
                    }
                }
            }
        }
        Environment::new(&mut cpu.state, self).subroutine_return();
    }

    fn hostfs_mos_f_rename(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let old_name = mos::get_mos_path_string(self, self._peek24(cpu.state.sp() + 3));
        let new_name = mos::get_mos_path_string(self, self._peek24(cpu.state.sp() + 6));

        if self.debug_hostfs {
            eprintln!("f_rename(\"{}\", \"{}\")", old_name, new_name);
        }

        match std::fs::rename(
            self.host_path_from_mos_path_join(&old_name),
            self.host_path_from_mos_path_join(&new_name),
        ) {
            Ok(_) => {
                // success
                cpu.state.reg.set24(Reg16::HL, 0);
            }
            Err(e) => match e.kind() {
                std::io::ErrorKind::NotFound => {
                    cpu.state.reg.set24(Reg16::HL, 4);
                }
                _ => {
                    cpu.state.reg.set24(Reg16::HL, 1);
                }
            },
        }
        Environment::new(&mut cpu.state, self).subroutine_return();
    }

    fn hostfs_mos_f_chdir(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let cd_to_ptr = self._peek24(cpu.state.sp() + 3);
        let cd_to = mos::get_mos_path_string(self, cd_to_ptr);

        if self.debug_hostfs {
            eprintln!("f_chdir({})", cd_to);
        }

        let new_path = self.mos_path_join(&cd_to);

        match std::fs::metadata(self.mos_path_to_host_path(&new_path)) {
            Ok(metadata) => {
                if metadata.is_dir() {
                    //eprintln!("setting path to {:?}", &new_path);
                    self.mos_current_dir = new_path;
                    cpu.state.reg.set24(Reg16::HL, 0);
                } else {
                    cpu.state.reg.set24(Reg16::HL, 1);
                }
            }
            Err(e) => match e.kind() {
                std::io::ErrorKind::NotFound => {
                    cpu.state.reg.set24(Reg16::HL, 4);
                }
                _ => {
                    cpu.state.reg.set24(Reg16::HL, 1);
                }
            },
        }
        Environment::new(&mut cpu.state, self).subroutine_return();
    }

    fn hostfs_mos_f_mount(&mut self, cpu: &mut Cpu<AgonMachine>) {
        // Reset the current directory
        self.mos_current_dir = MosPath(std::path::PathBuf::new());

        // always success. hostfs is mounted
        cpu.state.reg.set24(Reg16::HL, 0); // ok
        Environment::new(&mut cpu.state, self).subroutine_return();
    }

    fn hostfs_mos_f_unlink(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let path_str = {
            let ptr = self._peek24(cpu.state.sp() + 3);
            mos::get_mos_path_string(self, ptr)
        };
        let mut path = self.host_path_from_mos_path_join(&path_str);

        if self.debug_hostfs {
            eprintln!("f_unlink(\"{}\")", path_str);
        }

        if path.exists() && path.is_dir() {
            match std::fs::remove_dir(&path) {
                Ok(_) => {
                    cpu.state.reg.set24(Reg16::HL, 0); // ok
                }
                Err(_) => {
                    cpu.state.reg.set24(Reg16::HL, 7);
                }
            }
        } else {
            match std::fs::remove_file(&path) {
                Ok(_) => {
                    cpu.state.reg.set24(Reg16::HL, 0); // ok
                }
                Err(e) => match e.kind() {
                    std::io::ErrorKind::NotFound => {
                        let leafname = path.file_name().unwrap().to_str().unwrap().to_string();
                        if path.pop() {
                            if path.exists() {
                                // if our leafname included a wildcard (* or ?), then we should return 6 (invalid name)
                                if leafname.contains('*') || leafname.contains('?') {
                                    cpu.state.reg.set24(Reg16::HL, 6);
                                } else {
                                    // if the directory exists, then the file does not exist
                                    cpu.state.reg.set24(Reg16::HL, 4);
                                }
                            } else {
                                cpu.state.reg.set24(Reg16::HL, 5);
                            }
                        } else {
                            cpu.state.reg.set24(Reg16::HL, 4);
                        }
                    }
                    _ => {
                        // eprintln!("Error removing file: {:?}", e);
                        cpu.state.reg.set24(Reg16::HL, 1);
                    }
                },
            };
        }

        Environment::new(&mut cpu.state, self).subroutine_return();
    }

    fn hostfs_mos_f_opendir(&mut self, cpu: &mut Cpu<AgonMachine>) {
        //fr = f_opendir(&dir, path);
        let dir_ptr = self._peek24(cpu.state.sp() + 3);
        let path_ptr = self._peek24(cpu.state.sp() + 6);
        let path = mos::get_mos_path_string(self, path_ptr);

        if self.debug_hostfs {
            eprintln!("f_opendir(${:x}, \"{}\")", dir_ptr, path.trim_end());
        }

        match std::fs::read_dir(self.host_path_from_mos_path_join(&path)) {
            Ok(dir) => {
                // XXX should clear the DIR struct in z80 ram

                // store in map of z80 DIR ptr to rust ReadDir
                self.open_dirs.insert(dir_ptr, dir);
                cpu.state.reg.set24(Reg16::HL, 0); // ok
            }
            Err(e) => match e.kind() {
                std::io::ErrorKind::NotFound => {
                    cpu.state.reg.set24(Reg16::HL, 5);
                }
                _ => {
                    cpu.state.reg.set24(Reg16::HL, 1);
                }
            },
        }

        let mut env = Environment::new(&mut cpu.state, self);
        env.subroutine_return();
    }

    fn mos_path_to_host_path(&mut self, path: &MosPath) -> std::path::PathBuf {
        self.hostfs_root_dir.join(&path.0)
    }

    /**
     * Return a new MosPath, `new_fragments` joined to mos_current_dir
     */
    fn mos_path_join(&mut self, new_fragments: &str) -> MosPath {
        let mut full_path = match new_fragments.get(0..1) {
            Some("/") | Some("\\") => std::path::PathBuf::new(),
            _ => self.mos_current_dir.0.clone(),
        };

        for fragment in new_fragments.split(|c| c == '/' || c == '\\') {
            match fragment {
                "" | "." => {}
                ".." => {
                    full_path.pop();
                }
                "/" => {
                    full_path = std::path::PathBuf::new();
                }
                f => {
                    let abs_path = self.hostfs_root_dir.join(&full_path);

                    // look for a case-insensitive match for this path fragment
                    let matched_f = match std::fs::read_dir(abs_path) {
                        Ok(dir) => {
                            if let Some(ci_f) = dir.into_iter().find(|item| match item {
                                Ok(dir_entry) => {
                                    dir_entry.file_name().to_ascii_lowercase().into_string()
                                        == Ok(f.to_ascii_lowercase())
                                }
                                Err(_) => false,
                            }) {
                                // found a case-insensitive match
                                ci_f.unwrap().file_name()
                            } else {
                                std::ffi::OsString::from(f)
                            }
                        }
                        Err(_) => std::ffi::OsString::from(f),
                    };

                    full_path.push(matched_f);
                }
            }
        }

        MosPath(full_path)
    }

    fn host_path_from_mos_path_join(&mut self, new_fragments: &str) -> std::path::PathBuf {
        let rel_path = self.mos_path_join(new_fragments);
        self.mos_path_to_host_path(&rel_path)
    }

    fn hostfs_mos_f_truncate(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let fptr = self._peek24(cpu.state.sp() + 3);

        // truncate from current file position cursor
        match self.open_files.get(&fptr) {
            Some(mut f) => {
                match f.seek(SeekFrom::Current(0)) {
                    Ok(pos) => {
                        match f.set_len(pos) {
                            Ok(_) => {
                                // store new file len in fatfs FIL structure
                                self._poke32(fptr + mos::FIL_MEMBER_OBJSIZE, pos as u32);

                                // success
                                cpu.state.reg.set24(Reg16::HL, 0);
                            }
                            Err(_) => {
                                cpu.state.reg.set24(Reg16::HL, 1); // error
                            }
                        }
                    }
                    Err(_) => {
                        cpu.state.reg.set24(Reg16::HL, 1); // error
                    }
                }
            }
            None => {
                cpu.state.reg.set24(Reg16::HL, 1); // error
            }
        }
        Environment::new(&mut cpu.state, self).subroutine_return();
    }

    fn hostfs_mos_f_lseek(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let fptr = self._peek24(cpu.state.sp() + 3);
        let offset = self._peek32(cpu.state.sp() + 6);

        if self.debug_hostfs {
            eprintln!("f_lseek(${:x}, {})", fptr, offset);
        }

        match self.open_files.get(&fptr) {
            Some(mut f) => {
                match f.seek(SeekFrom::Start(offset as u64)) {
                    Ok(pos) => {
                        // save file position to FIL.fptr
                        self._poke32(fptr + mos::FIL_MEMBER_FPTR, pos as u32);
                        // success
                        cpu.state.reg.set24(Reg16::HL, 0);
                    }
                    Err(_) => {
                        cpu.state.reg.set24(Reg16::HL, 1); // error
                    }
                }
            }
            None => {
                cpu.state.reg.set24(Reg16::HL, 1); // error
            }
        }
        Environment::new(&mut cpu.state, self).subroutine_return();
    }

    fn hostfs_mos_f_stat(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let path_str = {
            let ptr = self._peek24(cpu.state.sp() + 3);
            mos::get_mos_path_string(self, ptr)
        };
        let filinfo_ptr = self._peek24(cpu.state.sp() + 6);
        let mut path = self.host_path_from_mos_path_join(&path_str);

        if self.debug_hostfs {
            eprintln!("f_stat(\"{}\", ${:x})", path_str, filinfo_ptr);
        }

        match std::fs::metadata(&path) {
            Ok(metadata) => {
                // clear the FILINFO struct
                z80_mem_tools::memset(self, filinfo_ptr, 0, mos::SIZEOF_MOS_FILINFO_STRUCT);

                self.hostfs_set_filinfo_from_metadata(filinfo_ptr, &path, &metadata);

                // success
                cpu.state.reg.set24(Reg16::HL, 0);
            }
            Err(e) => match e.kind() {
                std::io::ErrorKind::NotFound => {
                    let leafname = path.file_name().unwrap().to_str().unwrap().to_string();
                    if path.pop() {
                        if path.exists() {
                            // if our leafname included a wildcard (* or ?), then we should return 6 (invalid name)
                            if leafname.contains('*') || leafname.contains('?') {
                                cpu.state.reg.set24(Reg16::HL, 6);
                            } else {
                                // if the directory exists, then the file does not exist
                                cpu.state.reg.set24(Reg16::HL, 4);
                            }
                        } else {
                            cpu.state.reg.set24(Reg16::HL, 5);
                        }
                    } else {
                        cpu.state.reg.set24(Reg16::HL, 4);
                    }
                }
                _ => {
                    cpu.state.reg.set24(Reg16::HL, 1);
                }
            },
        }

        Environment::new(&mut cpu.state, self).subroutine_return();
    }

    fn hostfs_mos_f_open(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let fptr = self._peek24(cpu.state.sp() + 3);
        let filename = {
            let ptr = self._peek24(cpu.state.sp() + 6);
            // MOS filenames may not be valid utf-8
            mos::get_mos_path_string(self, ptr)
        };
        let path = self.mos_path_join(&filename);
        let mode = self._peek24(cpu.state.sp() + 9);
        if let Ok(metadata) = std::fs::metadata(self.mos_path_to_host_path(&path)) {
            if !metadata.is_file() {
                cpu.state.reg.set24(Reg16::HL, 4);
                Environment::new(&mut cpu.state, self).subroutine_return();
                return;
            }
        }
        if self.debug_hostfs {
            eprintln!(
                "f_open(fpts: ${:x}, filename: \"{}\", mode: ${:x})",
                fptr, &filename, mode
            );
        }

        match std::fs::File::options()
            .read(mode & mos::FA_READ != 0)
            .write(mode & mos::FA_WRITE != 0)
            .append(mode & mos::FA_OPEN_APPEND != 0)
            .create((mode & mos::FA_CREATE_NEW != 0) || (mode & mos::FA_CREATE_ALWAYS != 0))
            .truncate(mode & mos::FA_CREATE_ALWAYS != 0)
            .open(self.mos_path_to_host_path(&path))
        {
            Ok(mut f) => {
                // wipe the FIL structure
                z80_mem_tools::memset(self, fptr, 0, mos::SIZEOF_MOS_FIL_STRUCT);

                // Remember file cursor. Might not be start if FA_OPEN_APPEND
                let file_pos: u64 = f.seek(SeekFrom::Current(0)).unwrap();

                // save the size in the FIL structure
                let file_len = f.seek(SeekFrom::End(0)).unwrap();
                f.seek(SeekFrom::Start(file_pos)).unwrap();

                // store file len in fatfs FIL structure
                self._poke32(fptr + mos::FIL_MEMBER_OBJSIZE, file_len as u32);

                // store mapping from MOS *FIL to rust File
                self.open_files.insert(fptr, f);

                cpu.state.reg.set24(Reg16::HL, 0); // ok
            }
            Err(e) => match e.kind() {
                std::io::ErrorKind::NotFound => cpu.state.reg.set24(Reg16::HL, 4),
                _ => cpu.state.reg.set24(Reg16::HL, 1),
            },
        }
        Environment::new(&mut cpu.state, self).subroutine_return();
    }

    /// Advance the watchdog by the cycles batched since it was last settled.
    #[inline]
    fn settle_watchdog(&mut self) {
        let now = i64::from(self.cycle_counter.get());
        let elapsed = now - self.watchdog_settled;
        if elapsed > 0 {
            self.watchdog.advance(elapsed as u64, self.clockspeed_hz);
        }
        self.watchdog_settled = now;
    }

    fn refresh_watchdog_deadline(&mut self) {
        let deadline = self.watchdog.deadline(self.clockspeed_hz);
        self.watchdog_deadline = if deadline == u64::MAX {
            i64::MAX
        } else {
            let at = i128::from(deadline) - i128::from(self.watchdog.guest_cycles())
                + i128::from(self.watchdog_settled);
            at.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
        };
    }

    /// True once the watchdog has reached its deadline, or has an expiry
    /// latched. Checked per batch, by do_interrupts().
    #[inline(always)]
    fn watchdog_due(&self) -> bool {
        i64::from(self.cycle_counter.get()) >= self.watchdog_deadline
    }

    /// Advance the watchdog directly, as if by `cycles` guest cycles that
    /// left no other trace.
    #[cfg(test)]
    fn advance_watchdog(&mut self, cycles: u64) {
        self.settle_watchdog();
        self.watchdog.advance(cycles, self.clockspeed_hz);
        self.refresh_watchdog_deadline();
    }

    /// Deliver a watchdog expiry, once watchdog_due().
    #[cold]
    #[inline(never)]
    fn service_watchdog(&mut self, cpu: &mut Cpu<AgonMachine>) {
        self.settle_watchdog();
        match self.watchdog.take_expiry() {
            Some(f92_watchdog::Expiry::Nmi) => {
                // Enter the handler now, rather than at the next step, so a
                // maskable interrupt cannot be taken ahead of it.
                cpu.signal_nmi();
                cpu.accept_pending_ez80_nmi(self);
            }
            Some(f92_watchdog::Expiry::ChipReset) => {
                self.watchdog.reset_after_timeout();
                // The core takes the reset at the next instruction, resetting
                // its own state and calling handle_reset().
                cpu.signal_reset();
            }
            None => {}
        }
        self.refresh_watchdog_deadline();
    }

    /// Run the host filesystem replacement for a MOS FatFS routine, when pc
    /// is at one. Kept out of line, so execute_instruction stays small.
    #[inline(never)]
    fn hostfs_trap(&mut self, cpu: &mut Cpu<AgonMachine>, pc: u32) {
        // The core takes a pending reset or NMI before the instruction at pc.
        if cpu.state.reset_pending | cpu.state.nmi_pending {
            return;
        }
        // Don't use any cycles in hostfs functionality.
        // Why? fread (for example) can write to thousands
        // of memory locations, causing cycle_counter to get
        // big. applying so many cycles at once to hardware (PRTs, uart etc)
        // causes mad shit.
        let cycle_count = self.cycle_counter.get();

        if pc == self.mos_map.f_close {
            self.hostfs_mos_f_close(cpu);
        }
        if pc == self.mos_map.f_gets {
            self.hostfs_mos_f_gets(cpu);
        }
        if pc == self.mos_map.f_read {
            self.hostfs_mos_f_read(cpu);
        }
        if pc == self.mos_map.f_open {
            self.hostfs_mos_f_open(cpu);
        }
        if pc == self.mos_map.f_write {
            self.hostfs_mos_f_write(cpu);
        }
        if pc == self.mos_map.f_chdir {
            self.hostfs_mos_f_chdir(cpu);
        }
        if pc == self.mos_map.f_closedir {
            self.hostfs_mos_f_closedir(cpu);
        }
        if pc == self.mos_map.f_getlabel {
            self.hostfs_mos_f_getlabel(cpu);
        }
        if pc == self.mos_map.f_getcwd {
            self.hostfs_mos_f_getcwd(cpu);
        }
        if pc == self.mos_map.f_lseek {
            self.hostfs_mos_f_lseek(cpu);
        }
        if pc == self.mos_map.f_mkdir {
            self.hostfs_mos_f_mkdir(cpu);
        }
        if pc == self.mos_map.f_mount {
            self.hostfs_mos_f_mount(cpu);
        }
        if pc == self.mos_map.f_opendir {
            self.hostfs_mos_f_opendir(cpu);
        }
        if pc == self.mos_map.f_putc {
            self.hostfs_mos_f_putc(cpu);
        }
        if pc == self.mos_map.f_readdir {
            self.hostfs_mos_f_readdir(cpu);
        }
        if pc == self.mos_map.f_rename {
            self.hostfs_mos_f_rename(cpu);
        }
        if pc == self.mos_map.f_stat {
            self.hostfs_mos_f_stat(cpu);
        }
        if pc == self.mos_map.f_unlink {
            self.hostfs_mos_f_unlink(cpu);
        }
        if pc == self.mos_map.f_truncate {
            self.hostfs_mos_f_truncate(cpu);
        }
        // never referenced in MOS
        //if pc == self.mos_map._f_puts { eprintln!("Un-trapped fatfs call: f_puts"); }
        //if pc == self.mos_map._f_setlabel { eprintln!("Un-trapped fatfs call: f_setlabel"); }
        //if pc == self.mos_map._f_chdrive { eprintln!("Un-trapped fatfs call: f_chdrive"); }
        //if pc == self.mos_map._f_getfree { eprintln!("Un-trapped fatfs call: f_getfree"); }
        //if pc == self.mos_map._f_printf { eprintln!("Un-trapped fatfs call: f_printf"); }
        //if pc == self.mos_map._f_sync { eprintln!("Un-trapped fatfs call: f_sync"); }
        self.cycle_counter.set(cycle_count);
    }

    #[inline]
    pub fn execute_instruction(&mut self, cpu: &mut Cpu<AgonMachine>) {
        let pc = cpu.state.pc();
        // remember PC before instruction executes. the debugger uses this
        // when out-of-bounds memory accesses happen (since they can't be
        // trapped mid-execution)
        self.last_pc = pc;

        if self.enable_hostfs && pc < 0x20000 && self.flash_addr_u == 0 {
            self.hostfs_trap(cpu, pc);
        }

        if cpu.is_halted() {
            // HALT continues to consume M1 cycles, so peripherals keep ticking.
            self.use_cycles(4);
        } else {
            cpu.execute_instruction(self);
        }
    }

    #[inline(always)]
    fn apply_elapsed_cycles(&mut self) -> i32 {
        let cycles_elapsed = self.cycle_counter.get();
        if cycles_elapsed > 0 {
            self.total_cycles_elapsed = self
                .total_cycles_elapsed
                .wrapping_add(cycles_elapsed as u64);

            let peripheral_cycles = cycles_elapsed - self.cycles_before_peripheral_resume;
            if peripheral_cycles > 0 {
                for timer in &mut self.prt_timers {
                    timer.apply_ticks(peripheral_cycles as u16);
                }
                self.uart0.apply_ticks(peripheral_cycles);
                self.uart1.apply_ticks(peripheral_cycles);
            }
            self.cycle_counter.set(0);
            self.watchdog_settled -= i64::from(cycles_elapsed);
            self.watchdog_deadline = self
                .watchdog_deadline
                .saturating_sub(i64::from(cycles_elapsed));
            self.cycles_before_peripheral_resume = 0;
        }
        cycles_elapsed
    }

    #[inline]
    fn fire_interrupt(&mut self, cpu: &mut Cpu<AgonMachine>, vector: u32) {
        // A maskable interrupt releases the CPU from HALT before vectoring.
        cpu.state.halted = false;
        Environment::new(&mut cpu.state, self).interrupt(vector);
    }

    #[inline]
    pub fn fire_gpio_interrupts(
        &mut self,
        cpu: &mut Cpu<AgonMachine>,
        vector_base: u32,
        interrupts_due: u8,
    ) -> bool {
        if interrupts_due != 0 {
            for pin in 0..=7 {
                if interrupts_due & (1 << pin) != 0 {
                    self.fire_interrupt(cpu, vector_base + 2 * pin);
                    return true;
                }
            }
        }
        false
    }

    #[inline]
    pub fn do_interrupts(&mut self, cpu: &mut Cpu<AgonMachine>) {
        // The watchdog is serviced at the same granularity as interrupts:
        // up to interrupt_precision cycles after it expires.
        if self.watchdog_due() {
            self.service_watchdog(cpu);
        }
        // A pending reset is taken before any interrupt.
        if cpu.state.reg.get_iff1() && !cpu.state.reset_pending {
            // Interrupts in priority order
            for i in 0..self.prt_timers.len() {
                if self.prt_timers[i].irq_due() {
                    self.fire_interrupt(cpu, 0xa + 2 * (i as u32));
                    return;
                }
            }

            // fire uart interrupt
            if self.uart0.is_interrupt_due() {
                // character(s) to send
                self.fire_interrupt(cpu, 0x18); // uart0_handler
                return;
            }

            // UART1: RX data ready or TX FIFO empty.
            if self.uart1.is_interrupt_due() {
                self.fire_interrupt(cpu, 0x1a); // UART1
                return;
            }

            if self.i2c.is_interrupt_due() {
                self.fire_interrupt(cpu, 0x1c);
                return;
            }

            // fire gpio interrupts
            let b_int = self.gpios.b.get_interrupt_due();
            if self.fire_gpio_interrupts(cpu, 0x30, b_int) {
                return;
            }
            let c_int = self.gpios.c.get_interrupt_due();
            if self.fire_gpio_interrupts(cpu, 0x40, c_int) {
                return;
            }
            let d_int = self.gpios.d.get_interrupt_due();
            if self.fire_gpio_interrupts(cpu, 0x50, d_int) {
                return;
            }
        }
    }

    #[inline]
    fn debugger_tick(
        &mut self,
        debugger: &mut Option<debugger::DebuggerServer>,
        cpu: &mut Cpu<AgonMachine>,
    ) {
        if let Some(ref mut ds) = debugger {
            ds.tick(self, cpu);
        }
    }

    pub fn start(&mut self, debugger_con: Option<debugger::DebuggerConnection>) {
        let mut cpu: Cpu<AgonMachine> = Cpu::new_ez80();
        let mut debugger = if debugger_con.is_some() {
            Some(debugger::DebuggerServer::new(debugger_con.unwrap()))
        } else {
            None
        };

        match self.ram_init {
            RamInit::Random => {
                for i in 0..self.mem_external.len() {
                    self.mem_external[i as usize] = rand::thread_rng().gen_range(0..=255);
                }

                for i in 0..ONCHIP_RAM_SIZE {
                    self.mem_internal[i as usize] = rand::thread_rng().gen_range(0..=255);
                }
            }
            RamInit::Zero => {}
        }

        self.load_mos();

        cpu.state.set_pc(0);

        // This extra call is needed, or breakpoints at 0 don't work. I don't understand why :)
        self.debugger_tick(&mut debugger, &mut cpu);

        let cycles_per_ms: u64 = self.clockspeed_hz / 1000;
        let mut timeslice_start = std::time::Instant::now();
        loop {
            let mut cycle: u64 = 0;
            while cycle < cycles_per_ms {
                self.debugger_tick(&mut debugger, &mut cpu);
                if self.is_paused() {
                    break;
                }
                self.execute_instruction(&mut cpu);
                if self.cycle_counter.get() >= self.interrupt_precision {
                    cycle += self.apply_elapsed_cycles() as u64;
                    self.do_interrupts(&mut cpu);
                }
            }

            // perform a soft reset if requested
            if self.soft_reset.load(std::sync::atomic::Ordering::Relaxed) {
                // MOS soft reset code always runs from ADL mode.
                // and set_pc(0) will actually set pc := (mb<<16 + 0) in non-adl mode
                cpu.state.reg.adl = true;
                cpu.state.set_pc(0);
                self.soft_reset
                    .store(false, std::sync::atomic::Ordering::Relaxed);
            }

            while timeslice_start.elapsed() < std::time::Duration::from_millis(1) {
                std::thread::sleep(std::time::Duration::from_micros(500));
            }
            timeslice_start = timeslice_start
                .checked_add(std::time::Duration::from_millis(1))
                .unwrap_or(std::time::Instant::now());
        }
    }
}

#[cfg(test)]
#[path = "watchdog_fixture.rs"]
mod watchdog_fixture;

#[cfg(test)]
#[path = "watchdog_port_control.rs"]
mod watchdog_port_control;

#[cfg(test)]
#[path = "watchdog_tests.rs"]
mod watchdog_tests;

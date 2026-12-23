const HELP: &str = "\
The Fabulous Agon Emulator!

USAGE:
  fab-agon-emulator [OPTIONS]

OPTIONS:
  -b, --breakpoint      Set a breakpoint. --breakpoint can be used repeatedly
  --border rrggbb       Colour of border around Agon screen (default 000000)
  --caps-as-lctrl       Make the caps-lock key act as left-ctrl
  -d, --debugger        Enable the eZ80 debugger
  -f, --fullscreen      Start in fullscreen mode
  --firmware console8   Use console8 (MOS 2.x) firmware (default is platform)
  --firmware electron   Use ElectronOS firmware (default is platform)
  --firmware fb         Use eZ80 Framebuffer firmware (default is platform)
  --firmware quark      Use quark 1.04 firmware (default is platform)
  --firmware rainbow    Use Rainbow MOS firmware
  -h, --help            Prints help information
  --mode <n>            Start in a specific screen mode
  --mos PATH            Use a different MOS.bin firmware
  --mouse-accel <n>     Accelerate mouse by <n>x
  --precise-interrupts  Process interrupts and EZ80 hardware every cycle
  --printer-file <path> Append VDU 2 \"printer\" output to this file
  --ralt-hostkey        Use right-alt (AltGr) as the emulator host key
  --ram-size <KiB>      Set a non-standard RAM size (default is 512KiB)
  --scale 4:3           (default) Scale Agon screen to 4:3 aspect ratio
  --scale integer       Scale Agon screen to an integer multiple
  --scale stretch       Scale Agon screen to full window size
  --sdcard-img <file>   Use a raw SDCard image rather than the host filesystem
  --scrlock-as-caps     Make the scroll-lock key act as caps-lock
  --sdcard <path>       Sets the path of the emulated SDCard
  --uart1-baud <rate>   Open --uart1-device with the given baud rate
  --uart1-device <dev>  Link ez80 uart1 to this host serial device
  --uart1-esp8266       Emulate an ESP8266 Wi-Fi module (AT firmware) on uart1,
                        with network access through the host
                        With: --esp8266-trace
                            Log the AT conversation with the emulated ESP8266
  -u, --unlimited-cpu   Don't limit eZ80 CPU frequency
  --vdp <firmware.bin>  Run a real VDP firmware in full esp32 emulation 
  --verbose             Verbose mode (includes VDP DBGSerial messages)
  -z, --zero            Initialize ram with zeroes instead of random values
";

#[derive(Debug, Copy, Clone)]
#[allow(non_camel_case_types)]
pub struct FirmwareCombo {
    pub mos_bin: &'static str,
    pub vdp_bin: Option<&'static str>,
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub enum ScreenScale {
    StretchAny,
    Scale4_3,
    ScaleInteger,
}

#[derive(Debug)]
pub struct AppArgs {
    pub sdcard: Option<String>,
    pub sdcard_img: Option<String>,
    pub debugger: bool,
    pub breakpoints: Vec<u32>,
    pub unlimited_cpu: bool,
    pub fullscreen: bool,
    pub verbose: bool,
    pub zero: bool,
    pub scr_mode: Option<u8>,
    pub mouse_accel: f32,
    pub mos_bin: Option<std::path::PathBuf>,
    pub vdp_firmware_bin: Option<std::path::PathBuf>,
    pub firmware: FirmwareCombo,
    pub screen_scale: ScreenScale,
    pub border: u32,
    pub uart1_device: Option<String>,
    pub uart1_baud: Option<u32>,
    pub uart1_esp8266: bool,
    pub esp8266_trace: bool,
    pub printer_file: Option<String>,
    pub alternative_hostkey: bool,
    pub caps_as_lctrl: bool,
    pub scrlock_as_caps: bool,
    pub precise_interrupts: bool,
    pub ram_size: u32,
}

pub fn parse_args() -> Result<AppArgs, pico_args::Error> {
    let mut pargs = pico_args::Arguments::from_env();

    // for `make install`
    if pargs.contains("--prefix") {
        print!("{}", option_env!("PREFIX").unwrap_or(""));
        std::process::exit(0);
    }

    if pargs.contains(["-h", "--help"]) {
        print!("{}", HELP);
        std::process::exit(0);
    }

    let firmware_ver: Option<String> = pargs.opt_value_from_str("--firmware")?;
    let scale: Option<String> = pargs.opt_value_from_str("--scale")?;
    let border: String = pargs
        .opt_value_from_str("--border")?
        .unwrap_or("0".to_string());

    let args = AppArgs {
        sdcard: pargs.opt_value_from_str("--sdcard")?,
        sdcard_img: pargs.opt_value_from_str("--sdcard-img")?,
        debugger: pargs.contains(["-d", "--debugger"]),
        breakpoints: pargs.values_from_fn(
            ["-b", "--breakpoint"],
            |s: &str| -> Result<u32, pico_args::Error> {
                match parse_int(s) {
                    Some(n) => Ok(n),
                    None => {
                        println!(
                            "Error parsing --breakpoint. Expected an integer, but found {}",
                            s
                        );
                        std::process::exit(0);
                    }
                }
            },
        )?,
        unlimited_cpu: pargs.contains(["-u", "--unlimited_cpu"]),
        fullscreen: pargs.contains(["-f", "--fullscreen"]),
        alternative_hostkey: pargs.contains("--ralt-hostkey"),
        verbose: pargs.contains("--verbose"),
        zero: pargs.contains(["-z", "--zero"]),
        precise_interrupts: pargs.contains("--precise-interrupts"),
        caps_as_lctrl: pargs.contains("--caps-as-lctrl"),
        scrlock_as_caps: pargs.contains("--scrlock-as-caps"),
        scr_mode: pargs.opt_value_from_str("--mode")?,
        mouse_accel: pargs
            .opt_value_from_str("--mouse-accel")
            .unwrap()
            .unwrap_or(1.0),
        border: match u32::from_str_radix(border.as_str(), 16) {
            Ok(v) => v,
            Err(_) => {
                println!("Error parsing --border colour. Expected hex colour, eg ff0070");
                std::process::exit(0);
            }
        },
        screen_scale: match scale.unwrap_or("4:3".to_string()).as_str() {
            "4:3" => ScreenScale::Scale4_3,
            "stretch" => ScreenScale::StretchAny,
            "integer" => ScreenScale::ScaleInteger,
            s => {
                println!(
                    "Unknown --scale value: {}. Valid values are: 4:3, integer, stretch",
                    s
                );
                std::process::exit(0);
            }
        },
        mos_bin: pargs.opt_value_from_str("--mos")?,
        vdp_firmware_bin: pargs.opt_value_from_str("--vdp")?,
        uart1_device: pargs.opt_value_from_str("--uart1-device")?,
        uart1_baud: pargs.opt_value_from_str("--uart1-baud")?,
        uart1_esp8266: pargs.contains("--uart1-esp8266"),
        esp8266_trace: pargs.contains("--esp8266-trace"),
        printer_file: pargs.opt_value_from_str("--printer-file")?,
        firmware: if let Some(ver) = firmware_ver {
            match ver.as_str() {
                "quark" => FirmwareCombo {
                    mos_bin: "mos_quark.bin",
                    vdp_bin: Some("vdp_quark_firmware.bin"),
                },
                "platform" => FirmwareCombo {
                    mos_bin: "mos_platform.bin",
                    vdp_bin: Some("vdp_platform_firmware.bin"),
                },
                "console8" => FirmwareCombo {
                    mos_bin: "mos_console8.bin",
                    vdp_bin: Some("vdp_console8_firmware.bin"),
                },
                "rainbow" => FirmwareCombo {
                    mos_bin: "mos_rainbow.bin",
                    vdp_bin: None,
                },
                "rusty" => FirmwareCombo {
                    mos_bin: "mos_platform.bin",
                    vdp_bin: Some("vdp_rusty_firmware.bin"),
                },
                "electron" => FirmwareCombo {
                    mos_bin: "mos_electron.bin",
                    vdp_bin: Some("vdp_electron_firmware.bin"),
                },
                "fb" => FirmwareCombo {
                    mos_bin: "mos_fb.bin",
                    vdp_bin: None,
                },

                _ => {
                    println!("Unknown --firmware value: {}. Valid values are: platform, quark, console8, electron, fb", ver);
                    std::process::exit(0);
                }
            }
        } else {
            FirmwareCombo {
                mos_bin: "mos_platform.bin",
                vdp_bin: None,
            }
        },
        ram_size: pargs
            .value_from_str("--ram-size")
            .unwrap_or(512u32)
            .next_power_of_two()
            .min(16384),
    };

    if args.uart1_esp8266 && args.uart1_device.is_some() {
        eprintln!("Error: --uart1-esp8266 and --uart1-device can't be used together");
        std::process::exit(-1);
    }

    let remaining = pargs.finish();
    if !remaining.is_empty() {
        eprintln!("Warning: unused arguments left: {:?}.", remaining);
    }

    Ok(args)
}

/**
 * Parse an integer in any of the following formats:
 * 1234 (decimal)
 * 0x4d2 (hex)
 * &4d2 (hex)
 * $4d2 (hex)
 * 4d2h (hex)
 */
fn parse_int(s: &str) -> Option<u32> {
    let num = if s.starts_with('&') || s.starts_with('$') {
        u32::from_str_radix(s.get(1..s.len()).unwrap_or(""), 16).ok()
    } else if s.starts_with("0x") {
        u32::from_str_radix(s.get(2..s.len()).unwrap_or(""), 16).ok()
    } else if s.ends_with('h') || s.ends_with('H') {
        u32::from_str_radix(s.get(0..s.len() - 1).unwrap_or(""), 16).ok()
    } else {
        u32::from_str_radix(s, 10).ok()
    };

    num
}

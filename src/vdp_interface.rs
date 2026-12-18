// How many items in VDP uart0 buffer before it sets !CTS
pub const VDP_UART0_CTS_MAX: usize = 64;

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub width: u16,
    pub height: u16,
    pub frame_period_us: f64,
    pub rgb888: Vec<u8>,
}

pub trait VdpInterface {
    fn get_video_frame(&self) -> Frame;
    fn set_startup_screen_mode(&self, mode: u32);
    fn send_ps2_event(&self, ps2scancode: u16, is_down: bool);
    fn send_mouse_event(&self, dx: i16, dy: i16, dz: i8, buttons: u8);
    fn get_dbg_serial_byte(&self) -> Option<u8>;
    fn get_audio_samples(&self, len: usize) -> Vec<u8>;
    fn hard_reset(&self);
}

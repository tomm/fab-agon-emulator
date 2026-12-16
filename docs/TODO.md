# TODO

- [x] make debugger commands case-insensitive
- [x] allow multiple debugger commands on one line (separated by : maybe)

## Pie in the sky
- [ ] symbol support in debugger?
- [ ] gdbserver support?

## v2.0
- [ ] --renderer does nothing...
- [ ] printer_file feature needs dbg_serial_rx on host-vdp
- [ ] reflexe vdp sprews uart0 traffic to stdout...
- [ ] reflexe uart0 cts
- [ ] reflexe: DBGSerial is always empty??
- [ ] startup screen mode (host-vdp could support)
- [ ] mouse seems too fast on host-vdp

## EZ80 flaws and omissions
- [ ] Mixed mode push ((ismixed<<1) | isadl) to stack. I haven't implemented the ismixed part
- [ ] SLL opcode is a trap on ez80! emulator accepts it erroneously
- [ ] ez80f92 PRT gpio-b pin 1 source (vblank) not implemented
- [ ] ldir has wrong timing of first/last iteration (needs otirx fix)
- [ ] memory wait states are not honoured

## VDP flaws and omissions
- [ ] ESP32 RAM is unlimited. Figure out ESP32 PSRAM accounting issues (C++ custom allocators)
- [ ] vdp audio sample rate setting not implemented
- [ ] VDP key repeat rate settings are ignored, and host system key repeat is used. But maybe this is good.
- [ ] PAUSE key is subject to key repeat, which it is not on a real agon.
- [ ] Copper effects not implemented
- [ ] Hardware sprites not implemented

# TODO

## v2.0
- [ ] --renderer does nothing...
- [ ] startup screen mode (host-vdp could support)

- [ ] reflexe vdp sprews uart0 traffic to stdout...
- [ ] reflexe uart0 cts
- [ ] reflexe: DBGSerial is always empty??

- [ ] host-vdp: mouse seems too fast
- [ ] host-vdp: tile engine is insanely fast

## EZ80 flaws and omissions
- [ ] Mixed mode push ((ismixed<<1) | isadl) to stack. I haven't implemented the ismixed part
- [ ] ez80f92 PRT gpio-b pin 1 source (vblank) not implemented
- [ ] ldir has wrong timing of first/last iteration (needs otirx fix)
- [ ] memory wait states are not honoured

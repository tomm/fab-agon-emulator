# TODO

## v2.0
- [ ] host-vdp: mouse seems too fast

## EZ80 flaws and omissions
- [ ] Mixed mode push ((ismixed<<1) | isadl) to stack. I haven't implemented the ismixed part
- [ ] ez80f92 PRT gpio-b pin 1 source (vblank) not implemented
- [ ] ldir has wrong timing of first/last iteration (needs otirx fix)
- [ ] memory wait states are not honoured

# Guide to compiling the Fab Agon Emulator

Fab Agon Emulator's requires SDL3. Be sure to install SDL3 and its headers 
prior to attempting to build the emulator.

Before compiling (on all architectures), make sure the git submodules are up-to-date:

```
git submodule update --init
```

## Compiling for Linux

Install libsdl3. On Debian 13 or Ubuntu you want the `libsdl3-dev` package.

To make an optimised release build, run:

```
make
```

Then you can run the emulator with:

```
./fab-agon-emulator
```

You can also install to a prefix (eg /usr/local or $HOME/.local):

```
PREFIX=/usr/local make
sudo make install
```

### Optional features

The emulated ESP8266 Wi-Fi module (`--uart1-esp8266`) supports TCP and UDP
connections. To also support its SSL (TLS) connections, which adds the
`rustls` and `ring` crates to the build, enable the `esp8266-tls` feature:

```
make FEATURES=esp8266-tls
```

## Compiling for Linux (flatpak)

```
flatpak-builder --force-clean --user --install-deps-from=flathub \
  --repo=repo --install builddir dist_scripts/io.github.tomm.fab_agon_emulator.yml

flatpak run io.github.tomm.fab_agon_emulator

# Optionally, to make a distributable flatpak file
flatpak build-bundle repo fab_agon_emulator.flatpak io.github.tomm.fab_agon_emulator --runtime-repo=https://flathub.org/repo/flathub.flatpakrepo
```

## Compiling for Windows

### To build on Windows (MSYS2)

* Download [MSYS2](https://www.msys2.org/) and follow the instructions to install it.
* Download the `msys-init.sh` script from this repo (making sure to download the raw version instead of the html from github).
* Start MSYS2 in UCRT64 mode (there is a separate icon for each mode in the start menu, but you can just search for UCRT64).
* Run the init script with bash: `bash msys-init.sh`. It will update MSYS2, and then install all the build dependencies for the emulator.
* MSYS2 will probably restart after it installs the updates. If so, then run `bash msys-init.sh` again afterwards.
* Change to the project root: `cd fab-agon-emulator`
* **First time only** initialization: `git submodule update --init`
* Build the project: `make`
* Run the executable: `./fab-agon-emulator.exe`

## Compiling for Mac

Fab Agon Emulator can be compiled on Mac, and will generate a fat binary supporting
both Intel and Apple Silicon CPUs.

### Instructions

TODO

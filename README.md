# trmnl-sim

A simulator for TRMNL devices that runs **unmodified compiled firmware**: the merged image
you would flash at 0 (e.g. `FW1.8.17-trmnl.bin`), plus its ELF, the same path with the `.elf`
extension (`FW1.8.17-trmnl.elf`). It gives you a window with the e-paper display and an HTTP
control API for automated tests (the firmware's [integration suite](https://github.com/usetrmnl/trmnl-firmware/tree/main/spec)),
locally or in GitHub Actions.

You always say which image to run (`trmnl-sim <image>`). The board is the PlatformIO env the
firmware was built with: the `-<env>` in the image's file name (`FW1.8.17-trmnl.bin`), else
`--env`. Started without an image, the window asks which firmware to run, on two tabs:

- **Release firmware**: a device and a version from [the public list of
  releases](https://trmnl.com/api-docs#tag/flash-firmwares/GET/api/firmware/flash), which sets
  the board. Start downloads the image and ELF to `trmnl-sim/firmware/<env>/` in your cache
  directory, once per version. The board's flash is `trmnl-sim/flash/<env>.bin` in your config
  directory (unless `--flash` says otherwise), so its WiFi and API key carry over between
  versions, as on a reflashed device, and survive clearing the cache. Only builds published with
  an ELF can run; the others are listed greyed out.
- **Custom firmware**: a local image (setting the board from its name where it can), the board,
  and hot reload.

Both also take the MAC, whether to erase the flash and, for a board with a microSD slot (the
Frame), a folder to copy onto a new [SD card](#sd-cards). The window offers the last choice again,
apart from erasing (kept in `trmnl-sim/preferences.json` in your config directory).
The firmware's post-build steps write the image and its ELF; envs without a merge step in
the firmware's `platformio.ini` (e.g. `trmnl_test`, `local`, `WAVESHARE_397`) have none.

TRMNL devices:

- `trmnl`
- `trmnl_4clr`
- `TRMNL_X`
- `trmnl_gen2`
- `trmnl_gen2_4clr`
- `trmnl_frame`

BYOD boards (the firmware's other `device_list[]` rows):

- `seeed_xiao_esp32c3`
- `TRMNL_7inch5_OG_DIY_Kit`
- `TRMNL_7inch5_OG_DIY_Kit_3CLR`
- `TRMNL_7inch5_OG_DIY_Kit_6CLR`
- `TRMNL_4inch26_DIY_Kit`
- `seeed_reTerminal_E1001`
- `seeed_reTerminal_E1002`
- `seeed_reTerminal_E1004`
- `seeed_sticky`
- `xteink_x4`
- `xteink_x3`
- `WAVESHARE_397`
- `m5_paper_mono`
- `m5_paper_color`
- `TRMNL_X_PAPERS3`
- `TRMNL_X_LILYGO_T5PRO`
- `trmnl_steam`
- `TRMNL_X_SENSORIAC5`

## What is simulated

Common to all devices:

| Part | How |
|---|---|
| Boot | The real mask ROM (from Espressif's ROM ELFs) and your 2nd-stage bootloader: partition table, OTA slot selection, SHA-256 check, flash MMU, deep-sleep wake stubs |
| WiFi | A high-level model replaces the binary driver (scans, joins, soft-AP); lwIP, DHCP, DNS, TLS, AsyncTCP and the captive portal are the firmware's own |
| Network | A user-mode router/NAT (`vnet`) to the internet, or `--offline`. The host is `10.0.2.2`; an NTP server at `10.0.2.123` gives the host's clock (offline, NTP names resolve to it) |
| USB Ethernet | ESP32-S3: the USB OTG controller (DWC2) in host mode, with an optional RTL8153 adapter (CDC-ECM) on the same network as WiFi; the firmware's USB host library and CDC-ECM driver run for real (see [USB Ethernet](#usb-ethernet)) |
| Sleep | Deep sleep (timer and GPIO wake, RTC memory, correct wake cause) and light sleep (the radio is off: over 6 s of it with no 103 ms awake in between loses the AP, as a color refresh or a long screen wipe does) |
| Persistence | Flash is a file, so credentials, API key and SPIFFS/LittleFS survive restarts; `--erase` gives a factory-fresh device |

## Requirements

- Rust (stable, 1.85+).
- A PlatformIO build of the firmware (`pio run -e trmnl`, `-e TRMNL_X`, ... or a BYOD board's
  env). The X build also needs its `littlefs.bin`, which its post-build script downloads.
- The chips' mask ROM ELFs: the C3 and S3 ones come with PlatformIO's `tool-esp-rom-elfs`;
  the C5's production-silicon ROM (`esp32c5_rev100_rom.elf`) comes from Espressif's
  [esp-rom-elfs](https://github.com/espressif/esp-rom-elfs/releases), which
  `scripts/fetch-rom-elfs.sh` (run by `bin/setup`) puts in `rom/`. `--rom` or `TRMNL_SIM_ROM`
  overrides the search.
- PlatformIO needs Python; the integration tests (the firmware's
  [spec/](https://github.com/usetrmnl/trmnl-firmware/tree/main/spec)) need Ruby 3.2+ with Bundler.

## Quick start

```sh
bin/setup      # install Rust (rustup), a C toolchain, the ESP32 ROM ELFs
bin/build      # cargo build --release
bin/sim        # build, then run; the window asks for the image and the board
bin/sim ../trmnl-firmware/.pio/build/trmnl/FW1.8.17-trmnl.bin   # ... or say which
bin/sim ../trmnl-firmware/.pio/build/TRMNL_X/FW1.8.17-TRMNL_X.bin --erase   # extra arguments go to trmnl-sim
bin/test       # fmt, clippy, unit tests (the integration tests: ../trmnl-firmware/spec, rake spec)
bin/release    # bump the minor version (--patch: the patch), commit, tag, push: a GitHub release
```

Or by hand:

```sh
cargo build --release
./target/release/trmnl-sim ../trmnl-firmware/.pio/build/trmnl/FW1.8.17-trmnl.bin     # TRMNL OG
./target/release/trmnl-sim ../trmnl-firmware/.pio/build/trmnl_4clr/FW1.8.17-trmnl_4clr.bin  # TRMNL BWRY
./target/release/trmnl-sim ../trmnl-firmware/.pio/build/TRMNL_X/FW1.8.17-TRMNL_X.bin   # TRMNL X
./target/release/trmnl-sim ../trmnl-firmware/.pio/build/seeed_reTerminal_E1002/FW1.8.17-seeed_reTerminal_E1002.bin  # reTerminal E1002
./target/release/trmnl-sim ../trmnl-firmware/.pio/build/trmnl_gen2/FW1.8.17-trmnl_gen2.bin   # TRMNL OG gen 2 (ESP32-C5)
./target/release/trmnl-sim ../trmnl-firmware/.pio/build/trmnl_frame/FW1.8.20-trmnl_frame.bin   # TRMNL Frame (ESP32-C5)
```

The GUI's left utility panel has tabs for **Server** (the built-in mock server),
**Faults**, **NVS** and **BLE** (the mock Bluetooth controller's state, the decoded
advertisement, and a manual central for raw ATT exchanges); a tab is marked `*` while
something in it is live. Click the selected tab again to collapse the panel. While the
device's setup portal is up, a **Portal** tab appears and comes to the front, showing the
firmware's own setup page in an embedded system webview (WKWebView on macOS, WebView2 on
Windows; on Linux it links to your browser); it closes with the portal. **NVS**
shows the firmware's saved values, grouped by partition and namespace. Search by key, type, or value, copy values, and refresh
manually or automatically. Values are unmasked; blobs appear as hexadecimal bytes.
While the firmware is in deep sleep, you can add, edit, or delete preferences. Changes
are saved immediately without waking the device and take effect on its next wake.
See [Preferences](#preferences) for the HTTP API and editing constraints.

**A fresh device** (`--erase`) boots into WiFi setup. Its portal opens in the **Portal** tab
and is also at **http://127.0.0.1:8080/**: pick **TRMNL-Sim** (any password but `fail`) and a server. Use
`--mac D8:3B:DA:12:34:56` to run as your own device.

### Fault injection

The [control API](#control-api) (`POST /faults`), `--faults JSON` and the Ruby client inject
faults:

| Fault | JSON (`POST /faults`, `--faults`) | |
|---|---|---|
| Latency | `{"net": {"latency_ms": 300}}` | added to every packet towards the device |
| Packet loss | `{"net": {"loss": 0.1}}` | each packet, each direction |
| Bandwidth | `{"net": {"bandwidth_bps": 16000}}` | bytes per second, each direction |
| DNS failure | `{"net": {"dns": "servfail"}}` | or `nxdomain`, `empty`, `timeout` |
| No internet | `{"net": {"no_internet": true}}` | WiFi and DHCP work; everything else times out |
| Internet down | `{"net": {"offline": true}}` | only the host is reachable, like `--offline` |
| Cut connections | `{"net": {"tcp_cut": {"after_bytes": 20000, "stall": false, "port": 8080}}}` | new TCP connections get a RST (or stall) after N bytes towards the device |
| Power loss | `{"power_loss": {"partition": "nvs", "op": "program", "nth": 3, "cut": "torn"}}` | one-shot power cut at the `nth` flash `op` (`any`, `program`, `erase`) in a partition or `range`; `cut`: `before`, `torn` (half written) or `after` |
| I2C device absent | `{"i2c_absent": [85]}` | NACKs everything (X: `0x55` gauge, `0x44` touch bar, `0x20` expander, `0x68` PMIC, `0x18` accelerometer; Frame: `0x20`/`0x21` expanders, `0x48` PMIC, `0x55` gauge) |
| Panel stuck | `{"panel_busy_stuck": true}` | OG/BWRY/Frame: BUSY held; X: the PMIC never reports power good, on its PWR_GOOD pin or in its register |
| Light sleep never wakes | `{"light_sleep_no_wake": true}` | ESP32-C3: a light sleep that starts while it is set loses its timer and GPIO wake-ups; only a reset (the RTC watchdog's) ends it |
| Slow panel power | `{"panel_power_good_delay_ms": 50000}` | X: the PMIC reports power good this long after each power-up instead of ~1 ms (a slow board that still draws) |
| Modem unresponsive | `{"modem_unresponsive": true}` | X: the modem ignores AT commands |
| Modem AT errors | `{"modem_at_errors": ["AT+CWMODE"]}` | X: ERROR for AT commands starting with these |
| Modem firmware version | `{"modem_fw_version": "0.9.0"}` | X: `AT+FWVER?` reports this whatever image is flashed |
| Modem flash failure | `{"modem_flash_fail_after": 1048576}` | X: flashing the modem fails after this many bytes, leaving it half written (it no longer boots) |
| Chip temperature | `{"chip_temp_c": 60}` | the on-chip sensor reads this instead of 25 °C |
| Fuel gauge | `{"gauge_reset": true}` | X, Frame: the BQ27427 has a power-on reset (once) |
| Touch bar | `{"touch_bar": "reset"}` | X: the IQS323 resets (once); `"lockup"`, `"ati_error"` |
| Touch bar drift | `{"touch_bar_drift": {"zone": 0, "every_ms": 3000, "touch_ms": 100}}` | X: a pad (0 left, 1 middle, 2 right) drifts 11% below its baseline and taps itself every `every_ms`, asleep or awake, until the IQS323 is reset or re-tuned (the firmware's full init); it comes back only when set again with other values |
| SD card write-protected | `{"sd_write_protected": true}` | Frame: the card refuses every write (data response 0x0D, WP_VIOLATION in CMD13) |
| SD card unresponsive | `{"sd_unresponsive": true}` | Frame: the card never drives MISO, as if the slot were empty |

`POST /faults` merges (`null` clears one) and `DELETE /faults` clears all. Faults are the
environment, not device state: save points don't record them. Network faults also apply to
the X's modem requests (but packet loss) and to the [USB Ethernet](#usb-ethernet) adapter's network. HTTP faults (500s, bad JSON, cut or slow bodies) are
set per path on the Ruby mock server: `mock.set_fault("/api/display", status: 500)`.

A power cut shows on the console as `[sim] power lost: program #3 at 0xa060 ...`;
`GET /faults` lists the partition table and flash program/erase counts, and
`RUST_LOG=flash=trace` logs every program and erase.

### Built-in mock server

`--mock-server` (port 8090; `=0` for any) starts a TRMNL server in the simulator, so you can
drive the device's content without a trmnl.app account. The device URL is
`http://10.0.2.2:8090`; keep the port fixed, since the device remembers the URL.

Images added to it are resized and dithered to what the panel takes (1-bit BMP on the OG,
4-color PNG on the BWRY, 4-bit PNG on the X) with server-style filenames. The control API's
[`/mock` endpoints](#control-api) set the images and playlist, the display response (refresh
rate, special function, registration, friendly ID), fields for the next request only (a
firmware update, a reset; the Server tab's firmware update needs the app image chosen first,
or `--ota-firmware`), HTTP failures per route in the firmware's `scripts/mock_server.py`
syntax, and list the recorded requests.

Headless, e.g. for serial output or a screenshot:

```sh
trmnl-sim ../trmnl-firmware/.pio/build/trmnl/FW1.8.17-trmnl.bin --headless --seconds 60 --screenshot screen.png
```

Production builds don't log, so the simulator mirrors the firmware's `Log_*` messages to the
console (`[sim] log I: src/bl.cpp [701]: …`) for tests to wait on.

**A factory-fresh TRMNL X** (`--erase`) flashes its modem (about 13 s of virtual time), then
waits in shipment mode until docked (`POST /dock`) and restarts into setup.

**The TRMNL X's modem has its own flash**, kept in `<flash>.modem` next to the flash image
(copy both to copy a device; `--erase` removes it). It is written when the firmware flashes
the modem and decides what the modem does afterwards: `AT+FWVER?` reports the version found
in the image (ERROR for an image without the command, and for a modem that was never
flashed here, like the firmware the first units shipped with), and a flash that is erased
or half written (see the `modem_flash_fail_after` fault) doesn't boot, so the modem stays
silent until it is flashed again. For a modem firmware update, serve the image from the
host and point the firmware's URL at it with `--dns` (and `--host-port`).

**The TRMNL Frame** (`trmnl_frame`, the firmware's lib/frame) is an ESP32-C5 module with
4 MB of PSRAM driving a 31.5" 2560x1440 Spectra 6 panel through eight E Ink E2803
controllers, one band of the image each, on one SPI bus. Their chip selects, reset and 3.3 V
supply, the panel's power switches, the charger's status lines and the RGB LED are on two
TCA9555 I/O expanders (I2C 0x20, 0x21), which GPIO24 powers; an IST9201 PMIC (0x48, PG
following its EN pin) makes the panel's high voltages, and a BQ27427 gauge (0x55) measures the
battery. A refresh changes the glass only if the controllers were powered on and the PMIC's
rails are up. With the panel's own waveform it is the color refresh of the other Spectra 6
panels (about 19 s); after the firmware loads one (its 4 s fast mode for the loading and
message screens), that one plays (see [Loaded waveforms](#loaded-waveforms)). GPIO0 is the
button; BTN3 (GPIO4) and BTN4 (GPIO1) only wake the device: the window has them next to the
main button, and `POST /button {"down": true, "button": "BTN4"}` holds one. The LED's color
(cathodes on the expander pulled low) is `led` in `/status` and glows next to the buttons in
the window. The window draws the Frame as a picture frame, the same bezel on all four sides, in
oak by default (walnut, black and white in the Display section).

### Loaded waveforms

The fast and partial modes of the color panels replace the panel's built-in color refresh with
a waveform table the firmware loads into register 0x20: 800 bytes on the Spectra 6 panels
(TRMNL Frame, reTerminal E1002 and E1004, M5 Paper Color, the 7.3" DIY kit), 535 on the 4-color
ones (TRMNL BWRY). The simulator plays the table when it is selected (PSR's second byte, bit 7;
on the Frame, once one is loaded), so a change to a waveform shows in screenshots before it is
flashed to a device:

- every pixel code runs its own track of drive levels, starting from what is on the glass: a
  short push to black leaves grey, and a code whose track is empty keeps what it showed;
- the refresh lasts as long as the table's longest block, at the frame rate PLL (0x30) sets,
  with the weak levels at the voltages PWR (0x01) sets.

**This ranks waveforms; it does not predict shades.** The table's format and timing are measured
([epaper-lut-research](https://github.com/jonasniesner/epaper-lut-research)), but how far a frame
of drive moves the particles is an estimate, fitted to how one reTerminal E1004 ranked a dozen
waveforms by eye. The same numbers serve every Spectra 6 panel, and the 4-color ones have a
faster guess of their own. Not modelled: differences between waveforms that both reach full
black or white, ghosts of the previous image, temperature, and red, blue or green made by a
loaded table (they come out black, white or yellowish). The numbers are in one place, `Response`
in `src/devices/epd_waveform.rs`, with the observations behind them; its tests check those, so
they show what a change to the numbers breaks. Without a loaded table, color refreshes show
the full colors.

### Grayscale waveforms

The black-and-white panels play the firmware's waveform frame by frame too, so a changed gray
table shows in screenshots. A pixel starts from what is on the glass; every push moves it part of
the way to black or white.

| Panel | What is played |
|---|---|
| TRMNL OG and the other UC81xx panels | the LUT registers 0x21-0x25 (when PSR selects them), at PLL's frame rate and PWR's voltages (VDH, VDL, VDHR) |
| TRMNL X and the other parallel panels | the pushes of every scan FastEPD sends: its gray table (`u8_graytable`, `setCustomMatrix`), clears and pass counts, at the voltage the TPS65185's VADJ sets |
| SSD16xx boards | the custom LUT (0x32); its voltages are ignored |

The OG's newer panels have a fast, a 4-gray and a flicker-free partial waveform of their own,
picked by a forced temperature (0xE5 = 0x5A, 0x5F, 0x6E); the firmware uses them with the server's
`temperature_profile` `a`. Their frames aren't published: the simulated ones show the right
grays, in about the right time for the last two.

**As with the colors, this ranks waveforms; it does not predict shades.** Nothing here was
measured on a panel. The numbers are fitted so that the firmware's current tables come out as the
evenly spaced grays they are meant to be: 0/85/170/255 on the OG, 16 even steps on the X. So a real
panel's unevenness with today's table doesn't show, and a changed table shows its difference from
today's. On the X the size of a step says little, since the 16 levels are stretched to be
even. Not modelled: VCOM, temperature, and on the X the length of a scan (bus speed, delays
between scans): the simulated transfers take no time, so only the number and order of pushes
count.

### SD cards

The Frame has a microSD slot on its panel's SPI bus, selected by expander 1's pin 8 (the
firmware's `FrameSDInit`, lib/frame/src/epd.cpp, drives it low and passes the Arduino SD
library a dummy CS). The card is an SDHC card in SPI mode (`src/devices/sd_card.rs`): the
library's whole set (CMD0/8/58, ACMD41, CSD v2, CMD13, single and multi block reads and
writes, ACMD22/23) with CRCs checked once CMD59 turns them on. The slot is empty unless a card
is put in:

- `--sd-card 256M` (or `POST /sdcard {"inserted": true, "size_mb": 256}`, or the window's SD
  tab): a new card formatted as the SD Association's formatter would, one FAT partition (FAT16
  below 512 MiB, else FAT32) at 4 MiB;
- `--sd-card <folder>` (`"dir"`, the SD tab's *Insert folder…*, the launcher's *SD card*): a new card with a copy of a
  host folder's files and subfolders, sized to fit them (dotfiles are skipped);
- `--sd-card card.img` (`"image"`, *Insert image…*): a copy of a raw card image, from *Save
  image…* or `POST /sdcard/export {"path": "card.img"}`, or `dd` of a real card. The file is
  never changed.

Cards are sparse in memory, so a 32 GiB one costs only the blocks written. `GET /sdcard` lists
the files, `PUT /sdcard/file?path=/a.bmp` writes one (creating its directories),
`GET /sdcard/file?path=` reads one and `DELETE` removes it; the window's SD tab does the same.
The firmware caches the FAT it has mounted, so change files while it sleeps or before it
mounts the card. Save points keep the card and its contents.

### USB Ethernet

ESP32-S3 boards (the TRMNL X's Ethernet over USB, firmware PR #749) can have a **Realtek RTL8153
USB Ethernet adapter** (VID `0x0BDA`, PID `0x8153`) in their USB port: `--ethernet` from the
start, or `POST /ethernet {"plugged": true}` at any time. None is plugged in by default. The
simulator models the S3's USB OTG controller (Synopsys DWC2 in host mode, scatter/gather DMA:
`src/periph/usb_dwc.rs`) and the adapter behind its port (`src/devices/usb_ethernet.rs`), so the
firmware's own USB host library (enumeration, `usbh`, the HCD) and CDC-ECM driver run
unmodified: the adapter enumerates in its vendor configuration, the driver switches it to
configuration 2 (CDC-ECM), reads its MAC string, enables the data interface and gets the link
notification, and lwIP's DHCP client and TCP run over bulk transfers.

The adapter's frames go to a `vnet` router of their own, with the same addressing, DNS, NTP,
`--dns`, `--host-port` and `--offline` as WiFi: the host is `10.0.2.2` either way, and the device
gets `10.0.2.16` on Ethernet (`10.0.2.15` on WiFi), like a LAN with a wired and a wireless side.

| `POST /ethernet` key | |
|---|---|
| `plugged` | in the USB port (unplugging is a disconnect on the port) |
| `link` | a cable in the adapter's jack (default `true`); `false` reports no link (CDC NETWORK_CONNECTION 0) and passes no frames |
| `dhcp` | the router answers DHCP (default `true`); `false` gives link but never an address |

Keys left out keep their value; `--ethernet` takes the same JSON (`--ethernet='{"dhcp":false}'`).
`/status` reports `ethernet`: those three keys, `active` (the firmware enabled the CDC-ECM data
interface), `ip` (its DHCP lease), and the frames sent and received; it is `null` on chips
without a USB host port (C3, C5), where `POST /ethernet` answers 409. The console notes the data
interface being enabled, and frames the adapter mishandles as a real one would (a frame a multiple
of 64 bytes long that the host doesn't end with a zero-length packet is joined to the next).

The adapter is part of the environment, like the WiFi networks: a save point doesn't record it,
and restoring one keeps the current adapter. Every boot (and deep-sleep wake) powers the port off
and on, so the firmware enumerates it again. The S3's USB serial console keeps working while the
controller is in host mode (on the chip the PHY is switched over to the OTG controller).

**The TRMNL X's pose** feeds its BMA530 accelerometer (I2C `0x18`): it stands in landscape,
leaning back 15°, until `POST /orientation` (or the window's Orientation controls) turns it
to one of the firmware's orientations (`portrait_upright`, `landscape_left`,
`portrait_upside_down`, `landscape_right`), lays it `flat`, or sets `rotation`/`tilt` in
degrees. The reading follows the firmware's mounting of the chip (45° to the panel edges), so
rotation 90 is the pose the firmware draws at bb_epaper rotation 90. The window draws the
device turned to the nearest quarter, so content the firmware rotated for the pose reads
upright. The pose is a host setting like the WiFi environment: restoring a save point keeps
the current one.

## Command line

| Option | |
|---|---|
| `<firmware>` | Merged flash image (`FW1.8.17-trmnl.bin`); its ELF is the same path with `.elf` unless `--elf` says otherwise. Without it the window asks |
| `--env NAME` | The PlatformIO env the firmware was built with; picks the board. Default: the `-<env>` in the image's file name |
| `--flash PATH` | Flash image (default `sim-flash.bin` next to the firmware); the firmware is written on every start, NVS and SPIFFS are kept |
| `--erase` | Start from erased flash |
| `--mac AA:BB:..` | eFuse MAC, i.e. the device identity on the server |
| `--headless` | No window; serial output to stdout. Exits with status 2 if the CPU halts |
| `--control ADDR` | Serve the [control API](#control-api) and its [MCP server](#mcp-server), e.g. `127.0.0.1:7878` (port 0 = pick one) |
| `--turbo` | Don't pace to wall-clock time (see [Time](#time)) |
| `--fast-sleep` | Fast-forward deep sleeps |
| `--offline` | Only the host (`10.0.2.2`) and the NTP server are reachable |
| `--dns NAME=IP` | Answer DNS for NAME locally (repeatable). NAME can be an address, which redirects connections to it: `--dns 192.168.1.20=10.0.2.2` |
| `--portal-port N` | Host port for the captive portal (default 8080, 0 = any) |
| `--mock-server[=PORT]` | Start the [built-in mock server](#built-in-mock-server) (default 8090, 0 = any) |
| `--ota-firmware PATH` | App image (`firmware.bin`) the built-in server offers at `/firmware.bin` for OTA; its ELF (same path, `.elf`) is loaded too |
| `--hot-reload` | On each wake from deep sleep, reset or power cycle, load the firmware again if it or its ELF changed, and boot it from power-on (NVS and SPIFFS kept): rebuild and see it on the next wake |
| `--elf PATH` | The firmware's ELF (default: the firmware's path with `.elf`) |
| `--elf-dir DIR` | Also look here for the ELF of a build an OTA update installs (repeatable; see [HLE and OTA](#architecture)) |
| `--seconds S` | Stop after S seconds of virtual time |
| `--screenshot PNG` | Save the display when the run ends |
| `--screenshot-frame COLOR` | Put `--screenshot` inside the device frame: `black`, `white`, `oak` or `walnut` |
| `--panel-rev HEX` | What the panel's REV command returns (the `Panel-Rev` header) |
| `--rom PATH` | ROM ELF for the build's chip (or `$TRMNL_SIM_ROM`) |
| `--trace f1,f2` | Log every call to these firmware functions |
| `--profile` | Print where the CPU spent its time on exit |
| `--coverage FILE` | Write an lcov tracefile on exit (see [Code coverage](#code-coverage)) |
| `--coverage-root DIR` | Source paths relative to DIR, e.g. the firmware checkout (default: absolute) |
| `--coverage-include P,..` | Only report files under these prefixes, e.g. `src/,lib/` |
| `--memcheck[=halt]` | Check [memory use](#memory-checking); `=halt` stops at the first error |
| `--memcheck-suppress F,..` | Ignore violations with these functions in their stacks |
| `--gdb ADDR` | Serve the [GDB remote protocol](#debugging-with-gdb), e.g. `127.0.0.1:3333` (port 0 = pick one) |
| `--gdb-wait` | With `--gdb`: hold the CPU at its first instruction until GDB attaches |
| `--scale Z` | Initial display zoom (0 = fit) |
| `--restore FILE` | Start from a [save point](#save-points) (its flash and MAC replace `--flash`/`--mac`) |
| `--sensor NAME` | Environment sensor on an SPI-panel board's I2C (repeatable): `scd41`, `aht20` |
| `--wifi-networks JSON` | Access points in range, replacing the defaults (`ssid`, `password`, `rssi`, `channel`, `open`, `internet`, `enterprise`) |
| `--ethernet[=JSON]` | ESP32-S3: a [USB Ethernet](#usb-ethernet) adapter in the USB port from the start; JSON as for `POST /ethernet` (`{"link": false}`, `{"dhcp": false}`) |
| `--faults JSON` | Inject [faults](#fault-injection) from the start (repeatable, merged) |
| `--sd-card SIZE\|DIR\|IMAGE` | Frame: an [SD card](#sd-cards) in the slot: new (`256M`, `2G`), a copy of a folder's files, or a copy of a raw image |

The default networks are **TRMNL-Sim** (any password) and **Neighbors WiFi** (`hunter2hunter2`);
**TRMNL-Sim-5G** (channel 36) is seen only by 5 GHz radios (the C5 and the X's modem, which
then does all HTTP). Networks taking any password reject `fail`, to test a failed join.

**WPA2-Enterprise.** `"enterprise": {"username": "alice", "password": "s3cret"}` makes a
network 802.1X: it scans as `WIFI_AUTH_WPA2_ENTERPRISE` (ESP-AT `ecn` 5 on the X's modem),
and its server accepts only those EAP credentials (`null` or left out: anything but `fail`;
`"enterprise": true` accepts any). The firmware's `esp_wifi_sta_wpa2_ent_*` (IDF 4.4) or
`esp_eap_client_*` (IDF 5) configuration is checked at the join: the inner username (the
identity if none is set) and password must match, an identity must be set, and the station
must have 802.1X enabled. Rejected credentials disconnect with `802_1X_AUTH_FAILED` (23); an
802.1X station and a PSK or open network don't match (`NO_AP_FOUND`, 201), either way round.
The X's modem can't join one (`+CWJAP:4`); the firmware uses the S3's own radio for those.

```sh
curl -X POST 127.0.0.1:7878/wifi -d '{"networks": [{"ssid": "Corp",
  "enterprise": {"username": "alice", "password": "s3cret"}}, {"ssid": "TRMNL-Sim"}]}'
```

### Bluetooth

The mock backend runs the firmware's **real NimBLE host, GATT endpoints and
Espressif Security 1** over a portable simulated HCI controller. It has been
verified with the OG ESP32-C3 `trmnl` build using ESP-IDF 4.4.7. Other firmware
controller interfaces are not yet verified. Mock Bluetooth has no host radio or
platform framework dependencies.

```sh
bin/sim ../firmware/.pio/build/trmnl/FW1.8.17-trmnl.bin --headless --control 127.0.0.1:7878
```

Bluetooth is always mocked, on every host platform. It needs no host Bluetooth
adapter, permissions, or backend configuration and does not connect to physical
phones. `/status.bluetooth` reports `active` (`"mock"` while the guest controller
is initialized, otherwise `null`), `initialized` (controller enabled),
`advertising`, `connection`, `advertisement`, and `scan_response`.

The control API provides one mock central and raw ATT exchanges; discover GATT
handles by UUID from guest responses rather than assuming firmware handle numbers:

| POST path | JSON body | Response |
|---|---|---|
| `/bluetooth/connect` | `{}` | `connection` token |
| `/bluetooth/att` | `{"connection": TOKEN, "data": [10, HANDLE_LOW, HANDLE_HIGH]}` | ATT reply in `data` |
| `/bluetooth/receive` | `{"connection": TOKEN}` | Next notification/indication in `data`, or `[]` |
| `/bluetooth/disconnect` | `{"connection": TOKEN}` | Disconnect completion accepted |

For example, after `/status.bluetooth.advertising` becomes `true`, this script
connects, discovers primary GATT services, and disconnects (Python standard library only):

```python
import json
from urllib.request import Request, urlopen


def post(path, body):
    request = Request("http://127.0.0.1:7878" + path,
                      data=json.dumps(body).encode(),
                      headers={"Content-Type": "application/json"})
    with urlopen(request, timeout=15) as response:
        return json.load(response)


connection = post("/bluetooth/connect", {})["connection"]
try:
    reply = post("/bluetooth/att", {
        "connection": connection,
        "data": list(bytes.fromhex("100100ffff0028")),
    })
    print(bytes(reply["data"]).hex())
finally:
    post("/bluetooth/disconnect", {"connection": connection})
```

ATT errors are returned as ATT bytes, not turned into backend failures. A single
request may be pending; its limit is five seconds of virtual time, with an eight
second wall-clock bound when paused. Timeout discards the connection. Reset and
reconnect invalidate tokens, and pending requests are failed without replay.
Notifications are bounded to 64 queued packets; overflow disconnects the central.
Indications are acknowledged when queued. Write commands complete on enqueue.
The implemented radio is peripheral-only, one link, without SMP/link encryption;
application-layer Security 1 still executes in full. Central-role scanning and
whitelists are not implemented.

Firmware integration coverage lives in the firmware's [spec/](https://github.com/usetrmnl/trmnl-firmware/tree/main/spec),
with the shared Ruby simulator client and TLS mock. Its OG Bluetooth specs cover discovery,
QR-based Security 1, encrypted status, long writes, oversize rejection, reconnect,
wrong proof, reset invalidation, and encrypted WiFi/setup-code handoff:

```sh
cd ../trmnl-firmware/spec
ENVS=trmnl:full bundle exec rspec spec/core/og_bluetooth_spec.rb
```

See that repository's setup instructions for the QR decoder and `PAIRING_HOST` override
when testing firmware built for another setup server. The specs use offline networking
and a local TLS server; they do not contact the configured real server.

### Preferences

`GET /preferences` returns `{ "ok": true, "editable": bool, "entries": [...], "warnings": [...] }`.
Each entry contains `partition`, `namespace`, `key`, `type`, and `value`. Values are
strings: decimal integers, literal text, or space-separated hexadecimal blob bytes.
This preserves the full precision of 64-bit integers. Values are never masked.

`PUT /preferences` creates or replaces one key; `DELETE /preferences` deletes one.
Both accept JSON and return the updated snapshot. Partition, namespace and key are
required. PUT also requires `type` and a string `value`:

```sh
curl http://127.0.0.1:7878/preferences
curl -X PUT http://127.0.0.1:7878/preferences -H 'Content-Type: application/json' \
  -d '{"partition":"nvs","namespace":"data","key":"friendly_id","type":"string","value":"TEST123"}'
curl -X DELETE http://127.0.0.1:7878/preferences -H 'Content-Type: application/json' \
  -d '{"partition":"nvs","namespace":"data","key":"friendly_id"}'
```

Supported types: `string`, `blob`, `u8`, `u16`, `u32`, `u64`, `i8`, `i16`, `i32`, `i64`.
Arduino booleans are stored as `u8` (`"0"` or `"1"`). Names contain 1–15 UTF-8 bytes;
strings allow up to 3999 bytes. Blobs accept hexadecimal pairs with optional spaces.
An empty string or blob is allowed. Integer values must fit their declared type.

Reads work in any state. Mutations are checked on the emulator thread and require
**deep sleep**: paused active firmware, light sleep, and halted firmware are rejected.
Pausing an already sleeping device freezes its wake timer and still allows edits.
The device remains asleep with its existing wake schedule; use `POST /wake` to wake
it early. If the simulator process is closed, its HTTP API is unavailable.

Edits repack only the selected NVS partition, preserving namespace IDs and other
committed values, and reserve an erased page for firmware garbage collection. The
new flash image is atomically saved before live flash is replaced. Unreadable or
encrypted partitions, insufficient space, missing delete targets, invalid values,
and disallowed power states return HTTP 409 without applying the change. Malformed
requests return 400; a missing emulator response returns 504. Host edits bypass
simulated flash faults and do not count as guest program/erase operations.

Firmware integration coverage lives in the firmware's `spec/`, using its onboarded-device fixtures
and temporary flash copies:

```sh
cd ../trmnl-firmware/spec
ENVS=trmnl:full bundle exec rspec spec/general/tooling/preferences_spec.rb
```

The specs cover typed edits, validation, multi-page blobs, unchanged unrelated values,
active-CPU rejection, firmware reads after wake, and persistence across process restart.

### Time

Virtual time comes from executed cycles, paced to wall-clock time by default. `--turbo`
fast-forwards idle periods, but keeps to real time while the host network is waited on (not
for a connection a `tcp_cut` fault stalled: nothing more comes from the host), and while the
device waits for a person: its setup portal is up, or an X sleeps until it is docked or
touched. So no firmware timeout fires early. While a control API `wait` blocks, whoever drives
the device isn't about to act on it, and a device waiting for a person runs about 50 times
faster than real time (`POST /wifi {"portal_client": false}` lets an unattended portal run
flat out). A device that falls behind real time (a busy CPU on a busy host) doesn't catch up
later: it would skip its next wait before the host could answer. Deep sleep lasts its real
duration unless `--fast-sleep` (turbo only runs ahead until the panel has finished a refresh);
end it early with `POST /wake` or the button.

### Save points

A save point captures the device, e.g. "onboarded, asleep, showing image X", so you can
return to it without redoing setup: `POST /savepoint` / `POST /restore`, or `--restore FILE`.

- **Taken in deep sleep**, it keeps everything that survives deep sleep (flash, RTC memory
  and registers, the pending wake, the screen and panel RAM, the I2C chips, the modem image,
  battery, dock, WiFi) and resumes that sleep with the same time left.
- **Taken otherwise**, it keeps what survives pulling the battery (flash, screen, modem
  flash) and powers on from there.

Files are compressed (about 1 MB for an OG, 2.5 MB for an X) and tied to their firmware
build; restoring onto another build, or saving mid-refresh, is refused.

### Control API

`--control 127.0.0.1:7878` serves JSON over HTTP.

| | |
|---|---|
| `GET /status` | state, virtual time, display busy and refresh count, WiFi/IP, USB Ethernet adapter, portal URL, boot count, … |
| `POST /button {"down": bool}` | hold or release the button; `"button": "BTN3"` one of the board's others (`board.extra_buttons` in `/status`) |
| `POST /press {"ms": N}` | press for N virtual ms; returns after release (`"count": 2, "gap_ms": 150`: a double click) |
| `POST /touch {"zone": "left"\|"center"\|"right", "ms": N}` | TRMNL X touch bar tap (`"down": true/false`: hold / lift a finger) |
| `POST /gesture {"gesture": "swipe_next"\|"swipe_back"\|"flick_next"\|"flick_back"}` | TRMNL X slide (slide mode only) |
| `POST /dock {"docked": bool}` | TRMNL X magnetic dock |
| `POST /ethernet {"plugged": bool, "link": bool, "dhcp": bool}` | ESP32-S3: plug a [USB Ethernet](#usb-ethernet) adapter in or out, change its cable or DHCP (merged; 409 without a USB host port) |
| `POST /orientation {"orientation": "portrait_upright"}` | TRMNL X pose: a named orientation or `flat`, or `{"rotation": deg, "tilt": deg}` |
| `POST /reset`, `/power-cycle`, `/wake`, `/quit` | |
| `POST /wifi {"available": bool}` | network in or out of range; `{"networks": [...]}` replaces the access points; `{"portal_client": false}` lets an unattended portal run ahead in turbo |
| `POST /battery {"mv": N}` | |
| `POST /turbo {"on": bool}`, `/pause {"on": bool}` | |
| `POST /debug` | dump CPU state, backtrace, FreeRTOS task and board diagnostics to the console |
| `GET /console?since=N` | serial lines with absolute indices |
| `POST /wait {...}` | block on conditions (console, state, refreshes, WiFi, portal, `sim_time_s`: virtual time has got there), `timeout_s`, `settle_ms`; 408 on timeout, 409 if the CPU halted |
| `GET /screenshot[?x=&y=&w=&h=]` | grayscale PNG (0 = ink); RGB on color panels. `?frame=black`, `white`, `oak` or `walnut` gives the whole screen inside the device frame, as RGBA |
| `POST /screenshot/compare?tolerance=&max_ratio=[&x=&y=&w=&h=]` | PNG body in; `{"match", "diff_pixels", "diff_ratio"}` |
| `GET /mock` | built-in mock server state |
| `POST /mock/start {"port": N}`, `/mock/stop` | start (returns `device_url`) or stop it |
| `POST /mock/images?name=&current=1&dither=0&fit=contain\|cover\|stretch&raw=1` | add an image, converted for the panel (`raw=1`: served as is) |
| `GET /mock/images/NAME/expected`, `DELETE /mock/images/NAME` | the PNG the screen should show; remove it |
| `POST /mock/display {...}` | `image`, `refresh_rate`, `special_function`, `playlist`, `auto_advance`, `registered`, `friendly_id`, `api_key`, `extra` |
| `POST /mock/queue {...}`, `DELETE /mock/queue` | fields for the next `/api/display` answer only |
| `POST /mock/faults {"display": [...], "image": [...]}`, `DELETE /mock/faults[?route=]` | queue HTTP failures per route in `mock_server.py` syntax (`"503:2"`, `"timeout=20"`, `"slow=1024,20"`) |
| `POST /mock/files?path=/x.bin` | serve the body at that path |
| `GET /mock/requests?since=N` | recorded device requests |
| `POST /savepoint {"path"?: str, "label"?: str}` | take a [save point](#save-points); 409 if refused |
| `POST /restore {"path": str}` or `{"id": N}` | restore one; 409 on failure |
| `GET /savepoints` | the in-memory save points |
| `POST /coverage {"path": "x.info", "reset": bool}` | with `--coverage`: write the tracefile now, optionally start over |
| `GET /preferences` | NVS values, warnings, and whether editing is currently allowed |
| `PUT /preferences` | create/replace a typed NVS value during deep sleep |
| `DELETE /preferences` | delete an NVS key during deep sleep |
| `GET /memcheck` | with `--memcheck`: violations, suppressed ones, heap statistics, stack marks |
| `GET /faults` | injected faults, power losses, flash counts, the partition table |
| `POST /faults {...}`, `DELETE /faults` | merge [faults](#fault-injection); clear them all |
| `GET /sdcard` | the [SD card](#sd-cards) slot: whether a card is in, its size, block reads and writes, its files |
| `POST /sdcard {"inserted": bool, "size_mb": N, "dir": str, "image": str}` | insert a new card, one with a copy of a folder's files, or a copy of an image; `false` ejects |
| `GET /sdcard/file?path=`, `PUT /sdcard/file?path=`, `DELETE /sdcard/file?path=` | read (base64 in JSON), write (the raw body) or delete a file on the card |
| `POST /sdcard/export {"path": str}` | save the card as a raw image |
| `POST /mcp` | the [MCP server](#mcp-server) |

The endpoints are listed once, in `crates/sim-control/src/endpoints.rs`: the HTTP server
answers only those, and the MCP server offers each as a tool.

### MCP server

`/mcp` on the control address is a [Model Context Protocol](https://modelcontextprotocol.io)
server (Streamable HTTP, JSON answers) for AI agents, with one tool per control endpoint
(`status`, `press`, `wait`, `screenshot`, `mock_display`, `faults_set`, …):

```sh
bin/sim FW1.8.17-trmnl.bin --control 127.0.0.1:7878
claude mcp add --transport http trmnl-sim http://127.0.0.1:7878/mcp
```

A tool's arguments are the endpoint's body keys and query parameters (path parameters
too, e.g. `mock_expected_image {"name"}`), and a call runs exactly the HTTP request it
stands for, so validation, defaults and answers are the same. JSON answers come back as
text and structured content; an HTTP error status makes the result an error. PNG answers
(`screenshot`, `mock_expected_image`) are image content, also written to `save_to` if
given. Raw request bodies (`screenshot_compare`'s reference, `mock_add_image`,
`mock_add_file`) are given as `file`, a path on the simulator's machine, or `data_base64`.
Requests from non-local browser origins are refused.

Adding an endpoint means adding its row to `ENDPOINTS` (method, path, tool name, description,
parameters); the unit tests fail if a route the routers handle is missing from the table or
a row reaches no handler, and an unlisted route answers 404 over HTTP too.

### Debugging with GDB

`--gdb 127.0.0.1:3333` lets the toolchain's GDB debug the firmware as it runs, with the
firmware's ELF: breakpoints, single steps, watchpoints, registers, memory and backtraces with
source lines, on every chip.

```sh
bin/sim ../trmnl-firmware/.pio/build/trmnl/FW1.8.17-trmnl.bin --gdb 127.0.0.1:3333 --gdb-wait
~/.platformio/packages/tool-riscv32-esp-elf-gdb/bin/riscv32-esp-elf-gdb \
  ../trmnl-firmware/.pio/build/trmnl/FW1.8.17-trmnl.elf \
  -ex 'target remote 127.0.0.1:3333' -ex 'break setup' -ex continue
```

The S3 boards (TRMNL X, PaperS3, ...) use `tool-xtensa-esp-elf-gdb/bin/xtensa-esp32s3-elf-gdb`.

**In VS Code**, the firmware's `trmnl.code-workspace` has **Debug in simulator**: it builds
PlatformIO's selected env, runs it here held at reset, and attaches, so breakpoints set in the
editor catch the boot (`scripts/debug_sim.sh` in the firmware does the build-and-run part).

- **All-stop.** Attaching stops the whole machine (both S3 cores, virtual time); `continue`
  runs it again, Ctrl-C stops it. GDB threads are the cores: thread 1 is core 0, thread 2 the
  S3's APP_CPU once it runs. While a step runs, interrupts wait, so `next` stays in your code.
- **Breakpoints** cost nothing when unset and survive resets and deep-sleep wakes,
  so `break setup` catches every boot. Calls to [HLE](#architecture)-replaced
  functions (WiFi driver, sleep, ADC) complete in one step.
- **Watchpoints** (`watch`, `rwatch`, `awatch`) see the CPU's loads and stores, stopping after
  the accessing instruction; not writes the HLE or DMA makes.
- **Crashes stop in GDB** before the firmware's panic handler runs: a fatal CPU exception
  (illegal instruction, access fault, misaligned access, division by zero) shows as SIGILL,
  SIGSEGV, SIGBUS or SIGFPE at the faulting instruction; `continue` lets the panic handler take
  it. Breakpoint instructions (`ebreak`, `BREAK`) stop with SIGTRAP and are stepped over; a
  simulator halt shows as SIGABRT with its message.
- `monitor reset`, `monitor power-cycle` and `monitor wake` press the buttons; the status shows
  `debugger` (`/status` state, `/wait {"state": "debugger"}`) while stopped.

Memory reads are RAM, ROM and mapped flash; peripheral registers aren't read (some reads have
side effects). The host network keeps going while the target is stopped, so a long stop can
make a connection time out.

### Code coverage

`--coverage FILE` records which firmware instructions run (across resets and deep sleeps)
and at exit maps them to source lines through the ELF's DWARF line tables, writing an
[lcov](https://github.com/linux-test-project/lcov) tracefile with lines and functions hit
(0/1 per run). Source paths are absolute unless `--coverage-root` makes them relative to a
directory, e.g. the firmware checkout.

```sh
trmnl-sim ../trmnl-firmware/.pio/build/trmnl/FW1.8.17-trmnl.bin --headless --seconds 30 --coverage og.info \
  --coverage-root ../trmnl-firmware --coverage-include src/,lib/
```

`POST /coverage` (Ruby: `sim.write_coverage`) writes one mid-run; after an OTA both builds
are reported. The firmware's suite records coverage on every run and merges it into one report.

It costs about 5-8% of emulation speed. Not covered: the bootloader and ROM (no line
tables) and functions replaced by [HLE](#architecture) hooks (left out, not counted as
missed). A killed simulator writes no tracefile.

### Memory checking

`--memcheck` catches the firmware's memory bugs as they happen, with symbolized stacks:

- **heap-use-after-free**, **heap-buffer-overflow**, accesses to unallocated heap or
  allocator metadata, and **stack-overflow**;
- **double-free** and **invalid-free** (not passed on, so the heap stays consistent);
- **stack high-water marks** of every FreeRTOS task, flagged `low` within 256 bytes;
- heap statistics for internal RAM and PSRAM.

```
[sim] memcheck: heap-use-after-free: 1-byte read at 0x3fcaad88 (pc dns_gethostbyname_addrtype+0x8, task "tiT", core 0)
[sim]   backtrace: dns_gethostbyname_addrtype+0x8 <- dns_gethostbyname+0xa <- sntp_request+0x52 <- ...
[sim]   0x3fcaad88 is the start of a 16-byte block at 0x3fcaad88
[sim]   allocated by task "loopTask": _ZN6String12changeBufferEj+0x40 <- ... <- _ZN11Preferences9getStringEPKc6String+0x40
[sim]   freed by task "loopTask": _ZN6String10invalidateEv+0x1c <- _ZN6StringD2Ev+0x8 <- _ZN5Clock14setTimeFromNTPEv+0xec <- ...
```

Each distinct violation is reported once. `--memcheck=halt` stops at the first (`sim.wait`
then fails); `GET /memcheck` (Ruby: `sim.memcheck`) returns the full report, and a summary
prints at exit. The firmware's suite runs every simulator with `--memcheck=halt`.

How it works: HLE hooks on the IDF heap's `multi_heap_*` layer see every block. A shadow
byte per byte of SRAM and PSRAM marks live, freed, header and never-allocated bytes, and
every CPU load and store (but the allocator's own) is checked against it. Freed blocks wait
in a quarantine and `realloc` always moves, so stale pointers hit poisoned memory. It costs
about 5-12% when on.

Limitations: stacks are exact on the X but heuristic on the OG/BWRY (no frame pointers).
Aligned word loads may run past a block's end unreported (`strlen` does that), overflows
into another live block aren't seen, and static buffers and non-heap stacks aren't checked.

### CI

[.github/workflows/ci.yml](.github/workflows/ci.yml) runs format, clippy and unit tests, then
calls the firmware repository's integration workflow with this commit: it builds the firmware
and the headless simulator (`--no-default-features`, no GUI), runs the suite in its `spec/`
and uploads logs, screens and coverage. The firmware repository runs the same workflow on its
PRs. Adjust the
`usetrmnl/...` names if the repositories live elsewhere.

### Releases

`bin/release` bumps `Cargo.toml`'s minor version (`--patch`: the patch version), commits
`vX.Y.Z`, tags it and, after asking (`-y` doesn't), pushes both from a clean, up-to-date `main`.

[.github/workflows/release.yml](.github/workflows/release.yml) runs on a pushed `v*` tag
that matches `Cargo.toml`'s version (`v0.1.0`; a suffix like `v0.2.0-rc.1` makes a
prerelease). It builds Linux x86_64 (with the GUI, and headless for CI runners) and Windows
x86_64, each archived with the C3, S3 and C5 ROM ELFs in `rom/` next to the executable, and
macOS arm64 (Apple silicon) as `TRMNL Simulator.app` (the ROM ELFs in `Contents/Resources/rom`;
from a terminal, run `TRMNL Simulator.app/Contents/MacOS/trmnl-sim`), and publishes them with
`SHA256SUMS.txt` as a GitHub release. With the repository variable `MACOS_SIGNING` set to
`true` and the secrets the workflow lists, the app is signed with a Developer ID, notarized
and stapled; without them it is signed ad hoc. The app's icon,
[packaging/macos/AppIcon.icns](packaging/macos/AppIcon.icns), is rendered from the window
icon's SVG by `scripts/make-icns.sh`.

## Architecture

```
trmnl-sim (bin)        CLI, runner (pacing, power states, commands)
├─ arch/               CPU cores behind MemBus + GuestCpu traits (riscv.rs, xtensa.rs)
├─ soc/                one module per chip, implementing the chip-agnostic Machine trait
│  ├─ esp32c3/         memory map, peripherals, crypto/GDMA, boot flow, interrupt routing
│  ├─ esp32s3/         the same for the dual-core S3, plus PSRAM, LCD_CAM, USB console
│  └─ esp32c5/         the C5: CLIC, PCR/LP domain, cache MMU, AHB DMA, ECC/ECDSA, USB console
├─ periph/             IP blocks shared by chips (SYSTIMER, I2C engine, SHA, AES/RSA math, EC math,
│                      the DWC2 USB OTG host controller)
├─ board/              what's wired to the pins (spi_epd.rs: OG, BWRY and SPI-panel BYOD boards;
│                      trmnl_x.rs; trmnl_frame.rs; parallel_byod.rs: PaperS3, T5 Pro); Board trait
├─ devices/            e-paper controllers (UC8179/UC81xx, SSD16xx, dual-CS, parallel, the Frame's eight
│                      E2803s), SPI NOR flash, ESP-AT modem, I2C chips (TCA9535/TCA9555, TPS65185,
│                      IST9201, IQS323, BQ27427, BMA530, BQ27220, AXP2101, M5Stack PY32 and M5IOE1),
│                      USB devices (the RTL8153 Ethernet adapter), SPI-mode SD cards with FAT
│                      volumes (sd_card.rs)
├─ coverage/           executed-instruction bitmaps, DWARF line mapping, lcov output
├─ hle/                ESP-IDF function replacements by ELF symbol (WiFi driver, sleep,
│                      ADC), ISA-neutral; hooks can call back into guest code or wrap it
├─ memcheck.rs         heap tracker, shadow memory, stack marks (--memcheck)
└─ firmware.rs         build artifacts, ELF symbols, OTA slot and app selection
crates/
├─ sim-api/            the contract between the emulator thread and front-ends
├─ sim-ui/             egui desktop window
├─ sim-control/        HTTP control API
├─ sim-gdb/            GDB remote protocol stub (--gdb); the chip-specific parts are src/debug.rs
│                      and arch/gdb.rs (register maps)
├─ sim-bluetooth/      portable H4 controller; guest NimBLE/GATT stays in firmware
├─ mock-trmnl/         built-in mock TRMNL server and image conversion (/mock API)
└─ vnet/               user-mode router/NAT (smoltcp) + soft-AP client
```

**Chips and boards.** The image header names the chip (C3, S3 or C5); the board comes from
the PlatformIO env (the image's file name, `--env`, or picked in the window). The C3 and C5 share the
RISC-V core; the Xtensa windowed ABI is hidden behind a few `GuestCpu` calls, so the HLE
(WiFi for IDF 4.4 and 5.5, sleep, ADC) is the same code on every chip. A new board is a
`Board` plus its devices; a new chip is a `soc/` module.

**HLE and OTA.** Hooks are bound to the ELF's addresses. Each boot, the simulator
matches the slot's app descriptor to a known ELF, so an OTA to another build needs its ELF.
`--ota-firmware` and the Server tab's firmware picker load the one next to the image. For an
update from anywhere else, the descriptor's ELF SHA-256 finds it: any `.elf` in the
directories of the firmware, its ELF, `--ota-firmware` or `--elf-dir` that hashes to it. With
none, the run halts with a clear message. Coverage leaves out an app picked in the window or
found this way.

## Limitations

- ESP32-C3, ESP32-S3 and ESP32-C5 only (no classic ESP32). BYOD boards model what the
  firmware uses: no SD cards (only the Frame's slot), touch panels or power latches; charging only on the X, gen 2 and
  Frame.
- ESP32-C5: no ADC (HLE'd through `analogRead*`), LP core or PARLIO RX; the ECDSA accelerator
  only verifies; no WiFi 6 details or BLE.
- WiFi is modelled at the IDF driver API, not 802.11: signal, roaming and power save are canned.
- TRMNL OG: nothing on the I2C bus. No serial input on any device; USB data only as the S3's
  host port with the USB Ethernet adapter (no USB device mode, no other USB devices).
- USB Ethernet: the DWC2 model has no isochronous or split transfers, slave (FIFO) mode,
  suspend/resume signalling or packet-level errors, and polls interrupt endpoints like bulk ones
  (the periodic frame list's timing is not followed). The adapter models CDC-ECM only (its vendor
  configuration's endpoints NAK, Realtek's register requests STALL), passes every frame whatever
  its destination MAC (no packet filter), and its network is a separate NAT from WiFi's: with both
  up, a connection only works over the interface that opened it.
- TRMNL X: the accelerometer gives raw samples only (no orientation engine or INT1); the
  modem does station mode and HTTP GET only.
- TRMNL Frame: the E2803's register values and read answers are what the firmware needs (its
  status, temperature, power and VCOM reads), not a datasheet's; the LED's PWM brightness (it
  shows full on) and
  the expanders' interrupt lines are not modelled; the power rails' order and timing are not
  checked (only the PMIC's PG). SD cards are SPI mode only (no SDMMC host or 4-bit bus), with
  no card-detect switch, instant writes and no erase commands.
- Timing counts instructions (1 per cycle), not cycles; flash operations are instant.
- The e-paper model is exact in pixels but approximate in grays and ghosting; the color panels'
  built-in refresh is a fixed frame sequence, and what a waveform does to the glass
  ([color](#loaded-waveforms), [grayscale](#grayscale-waveforms)) is an estimate.
- OTA to another build needs its ELF in a searched directory.
- Save points: only deep-sleep ones keep chip state; a powered modem comes back off.

## Troubleshooting

- **"CPU exception at …"**: the message has symbolized registers and a stack scan;
  `--trace fn` logs calls into a suspect function.
- **The firmware seems stuck**: `--headless --seconds N --profile` shows where the CPU
  spends its time, often polling an unmodelled register.
- **An unmodelled register**: `RUST_LOG=trmnl_sim=trace` logs first accesses to them.
- **Memory corruption**: `--memcheck` (see [Memory checking](#memory-checking)) catches the
  bad access where it happens.
- **A crash or hang you want to step through**: `--gdb` (see [Debugging with GDB](#debugging-with-gdb))
  stops at the faulting instruction before the panic handler, or at any breakpoint.
- **A hang or crash on the TRMNL X**: `POST /debug` (Ruby: `sim.debug`) prints both cores'
  registers, a backtrace and the running task (`SIM_PEEK=addr,addr` adds memory words);
  `RUST_LOG=modem=debug` logs the AT traffic.

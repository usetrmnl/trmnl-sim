// Index loops over parallel per-core / per-timer arrays read clearer than zipped iterators.
#![allow(clippy::needless_range_loop)]

mod arch;
mod board;
mod coverage;
mod debug;
mod devices;
mod faults;
mod firmware;
mod hle;
mod memcheck;
mod nvs;
mod periph;
mod runner;
mod savepoint;
mod soc;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;

use devices::spi_flash::SpiFlash;

/// Run TRMNL firmware builds in a simulated device.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Merged flash image (e.g. FW1.8.17-trmnl.bin); its ELF is the same path with the .elf
    /// extension unless --elf says otherwise. Without one, the window asks for it.
    firmware: Option<PathBuf>,
    /// The PlatformIO environment the firmware was built with (e.g. trmnl, TRMNL_X,
    /// seeed_reTerminal_E1001); it picks the board. Default: the `-<env>` in the firmware's
    /// file name (FW1.8.17-trmnl.bin).
    #[arg(long)]
    env: Option<String>,
    /// Persistent flash image (NVS/SPIFFS survive restarts). Default: sim-flash.bin next to
    /// the firmware.
    #[arg(long)]
    flash: Option<PathBuf>,
    /// Erase flash (factory reset) before flashing the firmware.
    #[arg(long)]
    erase: bool,
    /// Run without a window; serial output goes to stdout.
    #[arg(long)]
    headless: bool,
    /// Stop after this many seconds of virtual time (headless).
    #[arg(long)]
    seconds: Option<f64>,
    /// Don't pace to wall-clock time.
    #[arg(long)]
    turbo: bool,
    /// Fast-forward deep sleeps (otherwise they last their real duration; end them early with Wake/button).
    #[arg(long)]
    fast_sleep: bool,
    /// Print a CPU profile and state on exit.
    #[arg(long)]
    profile: bool,
    /// WiFi MAC address burned into eFuse (the device's identity on the server), e.g. 7C:DF:A1:12:34:56
    #[arg(long, value_parser = parse_mac)]
    mac: Option<[u8; 6]>,
    /// Serve the HTTP control API for integration tests on this address (e.g. 127.0.0.1:7878).
    #[arg(long)]
    control: Option<std::net::SocketAddr>,
    /// Serve the GDB remote protocol on this address (e.g. 127.0.0.1:3333; port 0 picks one):
    /// `target remote` from the toolchain's GDB with the firmware's ELF.
    #[arg(long, value_name = "ADDR")]
    gdb: Option<String>,
    /// With --gdb: hold the CPU at its first instruction until GDB attaches.
    #[arg(long, requires = "gdb")]
    gdb_wait: bool,
    /// Start the built-in mock TRMNL server on this port (default 8090; 0 = any free port).
    /// The device reaches it at http://10.0.2.2:PORT. It can also be started from the window
    /// or the control API.
    #[arg(long, value_name = "PORT", num_args = 0..=1, default_missing_value = "8090")]
    mock_server: Option<u16>,
    /// Host port forwarded to the device's captive portal while it's in setup mode (0 = pick a free one).
    #[arg(long, default_value_t = 8080)]
    portal_port: u16,
    /// Hermetic networking: only the host (10.0.2.2 = 127.0.0.1) is reachable from the device.
    #[arg(long)]
    offline: bool,
    /// Answer DNS for NAME with IP, e.g. --dns api.example.com=10.0.2.2 (repeatable). NAME can
    /// be an address, for URLs with an IP literal: --dns 192.168.1.20=10.0.2.2.
    #[arg(long, value_parser = parse_dns)]
    dns: Vec<(String, std::net::Ipv4Addr)>,
    /// Send the device's connections to 10.0.2.2:GUEST to host port HOST instead, e.g.
    /// --host-port 8090=51234 for a device onboarded against a server that has since moved
    /// (repeatable).
    #[arg(long, value_name = "GUEST=HOST", value_parser = parse_host_port)]
    host_port: Vec<(u16, u16)>,
    /// ROM ELF for the build's chip (default: $TRMNL_SIM_ROM, else the simulator's rom/ directory,
    /// ~/.cache/trmnl-sim/rom-elfs or PlatformIO's tool-esp-rom-elfs).
    #[arg(long, env = "TRMNL_SIM_ROM")]
    rom: Option<PathBuf>,
    /// Save the e-paper contents as PNG when the run ends.
    #[arg(long)]
    screenshot: Option<PathBuf>,
    /// Put --screenshot inside the device frame of this color (black, white, oak or walnut).
    #[arg(long, value_name = "COLOR", requires = "screenshot")]
    screenshot_frame: Option<sim_api::Bezel>,
    /// Initial display zoom (0 = fit to window).
    #[arg(long, default_value_t = 0.0)]
    scale: f32,
    /// App image (firmware.bin) the built-in server offers for OTA updates, at
    /// /firmware.bin; its ELF (the same path with .elf) is loaded so the device can boot it.
    #[arg(long, value_name = "PATH")]
    ota_firmware: Option<PathBuf>,
    /// The firmware's ELF (default: the firmware's path with the .elf extension).
    #[arg(long, value_name = "PATH")]
    elf: Option<PathBuf>,
    /// Whenever the device boots again (wake from deep sleep, reset button, power cycle), load
    /// the firmware again if it (or its ELF) has changed, and boot it from power-on, as after
    /// flashing it: rebuild and see it on the next wake without restarting the simulator.
    #[arg(long)]
    hot_reload: bool,
    /// Where else to look for the ELF of a build an OTA update installs (repeatable). The
    /// directories of the firmware, its ELF and --ota-firmware are searched first; the app's
    /// recorded ELF SHA-256 picks the file.
    #[arg(long, value_name = "DIR")]
    elf_dir: Vec<PathBuf>,
    /// Run the IDF driver for esp_lcd i80 color transfers instead of sending the bytes
    /// natively (much slower; for debugging the display path).
    #[arg(long)]
    no_hle_lcd: bool,
    /// Log calls to these firmware functions (comma separated symbol names).
    #[arg(long, value_delimiter = ',')]
    trace: Vec<String>,
    /// Record which firmware instructions execute and write an lcov tracefile here when
    /// the run ends (or on POST /coverage).
    #[arg(long, value_name = "FILE")]
    coverage: Option<PathBuf>,
    /// Write coverage paths under this directory relative to it, e.g. the firmware checkout
    /// (default: absolute paths).
    #[arg(long, value_name = "DIR")]
    coverage_root: Option<PathBuf>,
    /// Only report source files whose (relative) path starts with one of these, e.g.
    /// src/,lib/ (repeatable).
    #[arg(long, value_name = "PREFIX", value_delimiter = ',')]
    coverage_include: Vec<String>,
    /// Check the firmware's memory use: heap use-after-free, overflows, double and invalid
    /// frees, stack high-water marks. `--memcheck` reports and carries on, `--memcheck=halt`
    /// stops at the first violation.
    #[arg(long, value_name = "MODE", num_args = 0..=1, require_equals = true, default_missing_value = "log",
          value_parser = ["log", "halt"])]
    memcheck: Option<String>,
    /// Tolerate known memory bugs: a violation is ignored if one of these functions is in
    /// its backtrace or in its block's allocation or free stack (comma separated).
    #[arg(long, value_name = "FUNCTIONS", value_delimiter = ',')]
    memcheck_suppress: Vec<String>,
    /// Panel revision returned by the UC8179 REV command.
    #[arg(long, default_value = "0x0a0c1b2c", value_parser = parse_u32)]
    panel_rev: u32,
    /// Start from a save point file (taken with this firmware build) instead of booting.
    /// Its flash replaces the --flash image.
    #[arg(long, value_name = "FILE")]
    restore: Option<PathBuf>,
    /// Environment sensor on the I2C header of an SPI-panel board (repeatable): scd41, aht20.
    #[arg(long, value_enum)]
    sensor: Vec<board::spi_epd::Sensor>,
    /// Access points in range of the device's own radio, replacing the defaults: a JSON
    /// array, e.g. '[{"ssid":"TRMNL_QA","rssi":-40},{"ssid":"Home","password":"pw"}]'
    /// (keys: ssid, password, rssi, channel, open, internet).
    #[arg(long, value_name = "JSON")]
    wifi_networks: Option<String>,
    /// Plug a USB Ethernet adapter (RTL8153, CDC-ECM) into an ESP32-S3's USB port from the start:
    /// `--ethernet` with link and DHCP, or JSON as for POST /ethernet, e.g.
    /// `--ethernet='{"dhcp":false}'` (link but no address) or `'{"link":false}'` (no cable).
    #[arg(long, value_name = "JSON", num_args = 0..=1, require_equals = true, default_missing_value = "{}")]
    ethernet: Option<String>,
    /// Put a microSD card in the board's slot (TRMNL Frame): a size such as 256M or 2G for a
    /// new card formatted with one FAT partition; a directory, for a new card with a copy of
    /// its files; or a raw image file. The card is a copy (POST /sdcard/export saves it).
    #[arg(long, value_name = "IMAGE|SIZE")]
    sd_card: Option<String>,
    /// Inject faults from the start: JSON as for POST /faults, e.g. '{"net":{"dns":"servfail"}}'
    /// (repeatable; later ones are merged into earlier ones).
    #[arg(long, value_name = "JSON")]
    faults: Vec<String>,
}

/// Every PlatformIO environment the simulator has a board for, with the board's name.
fn board_envs() -> Vec<(&'static str, &'static str)> {
    let mut v = vec![(board::trmnl_x::ENV, "TRMNL X"), (board::trmnl_frame::ENV, board::trmnl_frame::NAME)];
    v.extend(board::spi_epd::SPECS.iter().flat_map(|s| s.envs.iter().map(|e| (*e, s.name))));
    v.extend(board::parallel_byod::SPECS.iter().flat_map(|s| s.envs.iter().map(|e| (*e, s.name))));
    v
}

fn parse_dns(s: &str) -> Result<(String, std::net::Ipv4Addr), String> {
    let (name, ip) = s.split_once('=').ok_or("expected NAME=IP")?;
    Ok((name.to_string(), ip.parse().map_err(|e| format!("{e}"))?))
}

fn parse_host_port(s: &str) -> Result<(u16, u16), String> {
    let (guest, host) = s.split_once('=').ok_or("expected GUEST=HOST")?;
    Ok((guest.parse().map_err(|e| format!("{e}"))?, host.parse().map_err(|e| format!("{e}"))?))
}

fn parse_mac(s: &str) -> Result<[u8; 6], String> {
    let parts: Vec<u8> =
        s.split([':', '-']).map(|p| u8::from_str_radix(p, 16).map_err(|e| e.to_string())).collect::<Result<_, _>>()?;
    parts.try_into().map_err(|_| "expected 6 bytes like 7C:DF:A1:12:34:56".to_string())
}

fn parse_u32(s: &str) -> Result<u32, String> {
    let s = s.trim_start_matches("0x");
    u32::from_str_radix(s, 16).map_err(|e| e.to_string())
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    // The launcher (with the GUI) may fill in options.
    #[cfg_attr(not(feature = "gui"), allow(unused_mut))]
    let mut cli = Cli::parse();
    let envs: Vec<&str> = board_envs().into_iter().map(|(e, _)| e).collect();
    let (env, firmware) = match &cli.firmware {
        Some(f) => {
            let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let env = match &cli.env {
                Some(e) => e.clone(),
                None => sim_api::env_in_file_name(&name, envs.iter().copied())
                    .with_context(|| {
                        format!(
                            "no board's env in the file name {name:?} (as -<env>): pass --env (known: {})",
                            envs.join(", ")
                        )
                    })?
                    .to_string(),
            };
            (env, f.clone())
        }
        None if cli.headless => anyhow::bail!("--headless needs the firmware image"),
        #[cfg(feature = "gui")]
        None => {
            let boards = board_envs()
                .into_iter()
                .map(|(env, name)| sim_ui::BoardChoice {
                    env: env.into(),
                    name: name.into(),
                    sd_slot: env == board::trmnl_frame::ENV,
                })
                .collect();
            let Some(l) = sim_ui::launch(boards, cli.env.clone())? else { return Ok(()) };
            // What the launcher sets; the rest stays as given on the command line.
            cli.mac = l.mac.or(cli.mac);
            cli.flash = cli.flash.take().or(l.flash);
            cli.erase |= l.erase;
            cli.hot_reload |= l.hot_reload;
            cli.sd_card = cli.sd_card.take().or(l.sd_card.map(|d| d.to_string_lossy().into_owned()));
            (l.env, l.firmware)
        }
        #[cfg(not(feature = "gui"))]
        None => anyhow::bail!("built without the `gui` feature: pass the firmware image"),
    };
    let elf = cli.elf.clone().unwrap_or_else(|| firmware.with_extension("elf"));
    let fw = firmware::Firmware::from_merged(&firmware, &elf)?;
    let fw_dir = firmware.parent().map(PathBuf::from).unwrap_or_default();
    let restore = cli.restore.as_deref().map(savepoint::SavePoint::load).transpose()?;
    let flash_path = cli.flash.clone().unwrap_or_else(|| fw_dir.join("sim-flash.bin"));
    let flash_data = firmware::prepare_flash(&flash_path, fw.flash_size, &fw, cli.erase)?;
    let flash = SpiFlash::new(flash_data, Some(flash_path.clone()));

    let rom_name = match fw.chip_id {
        firmware::CHIP_ESP32C3 => soc::esp32c3::ROM_ELF,
        firmware::CHIP_ESP32S3 => soc::esp32s3::ROM_ELF,
        firmware::CHIP_ESP32C5 => soc::esp32c5::ROM_ELF,
        other => {
            anyhow::bail!("unsupported chip id {other} in the firmware image (supported: ESP32-C3, ESP32-S3, ESP32-C5)")
        }
    };
    let rom_path = match &cli.rom {
        Some(p) => p.clone(),
        None => firmware::find_rom_elf(rom_name).with_context(|| {
            format!(
                "{rom_name} not found: pass --rom, set TRMNL_SIM_ROM, run scripts/fetch-rom-elfs.sh, or \
                 `pio pkg install -g -t platformio/tool-esp-rom-elfs`"
            )
        })?,
    };
    let rom = std::fs::read(&rom_path)?;

    // The app an OTA update may install, with its ELF next to it.
    let extra_elfs: Vec<PathBuf> = cli.ota_firmware.iter().map(|p| p.with_extension("elf")).collect();
    let mut apps = vec![(fw.elf_sha256, fw.symbols.clone(), fw.name.clone())];
    for p in &extra_elfs {
        let a = firmware::ExtraApp::from_elf(p)?;
        apps.push((a.elf_sha256, a.symbols, a.name));
    }
    let dir_of = |p: &PathBuf| p.parent().map(PathBuf::from).unwrap_or_default();
    let search = [&firmware, &elf].into_iter().chain(&cli.ota_firmware).map(dir_of).chain(cli.elf_dir.clone());
    let elf_search = firmware::ElfSearch::new(search.collect());

    let memcheck_mode = cli.memcheck.as_deref().map(|m| match m {
        "halt" => memcheck::Mode::Halt,
        _ => memcheck::Mode::Log,
    });
    let net = vnet::NetConfig {
        offline: cli.offline,
        dns_overrides: cli.dns.clone(),
        host_ports: cli.host_port.clone(),
        ..Default::default()
    };

    let parallel_spec = board::parallel_byod::find(&env);
    let spi_spec = board::spi_epd::find(&env);
    let frame_board = env == board::trmnl_frame::ENV;
    if parallel_spec.is_none() && spi_spec.is_none() && env != board::trmnl_x::ENV && !frame_board {
        anyhow::bail!("unknown PlatformIO environment {env:?} (known: {})", envs.join(", "));
    }
    let (board, frame, panel): (Box<dyn board::Board>, sim_api::SharedFrame, mock_trmnl::Panel) = match spi_spec {
        Some(spec) => {
            let chip = match spec.chip {
                board::spi_epd::Chip::Esp32c3 => firmware::CHIP_ESP32C3,
                board::spi_epd::Chip::Esp32s3 => firmware::CHIP_ESP32S3,
                board::spi_epd::Chip::Esp32c5 => firmware::CHIP_ESP32C5,
            };
            if chip != fw.chip_id {
                anyhow::bail!("the {} is a {:?} board, but the firmware is for another chip", spec.name, spec.chip);
            }
            let b = board::spi_epd::SpiEpdBoard::new(spec, cli.panel_rev, &cli.sensor);
            let frame = b.panel.frame();
            (Box::new(b), frame, spec.panel.mock_panel())
        }
        None if frame_board => {
            if fw.chip_id != firmware::CHIP_ESP32C5 {
                anyhow::bail!("the TRMNL Frame is an ESP32-C5 board, but the firmware is for another chip");
            }
            let b = board::trmnl_frame::TrmnlFrame::new();
            let frame = b.panel.frame();
            let (w, h) = (devices::frame_epd::WIDTH as u32, devices::frame_epd::HEIGHT as u32);
            (Box::new(b), frame, mock_trmnl::Panel::new(mock_trmnl::Inks::Spectra6, w, h))
        }
        None if parallel_spec.is_some() => {
            let spec = parallel_spec.unwrap();
            let chip = match spec.chip {
                board::spi_epd::Chip::Esp32c3 => firmware::CHIP_ESP32C3,
                board::spi_epd::Chip::Esp32s3 => firmware::CHIP_ESP32S3,
                board::spi_epd::Chip::Esp32c5 => firmware::CHIP_ESP32C5,
            };
            if chip != fw.chip_id {
                anyhow::bail!("the {} is a {:?} board, but the firmware is for another chip", spec.name, spec.chip);
            }
            let b = board::parallel_byod::ParallelByodBoard::new(spec);
            let frame = b.panel.frame();
            let (w, h) = {
                let f = frame.lock();
                (f.width, f.height)
            };
            (Box::new(b), frame, mock_trmnl::Panel::new(mock_trmnl::Inks::Gray16, w as u32, h as u32))
        }
        None => {
            if fw.chip_id != firmware::CHIP_ESP32S3 {
                anyhow::bail!("the TRMNL X is an ESP32-S3 board, but the firmware is for another chip");
            }
            let modem_mac = cli.mac.map(|mut m| {
                m[5] = m[5].wrapping_add(2);
                m
            });
            // The modem's flash lives next to the S3's: `<flash>.modem`.
            let mut modem_flash = flash_path.clone().into_os_string();
            modem_flash.push(".modem");
            let modem_flash = std::path::PathBuf::from(modem_flash);
            if cli.erase {
                let _ = std::fs::remove_file(&modem_flash);
            }
            let modem_mac = modem_mac.unwrap_or([0x7c, 0xdf, 0xa1, 0x5e, 0x1a, 0x2d]);
            let b = board::trmnl_x::TrmnlX::new(modem_mac, &net, Some(modem_flash));
            let frame = b.panel.frame();
            (Box::new(b), frame, mock_trmnl::Panel::X)
        }
    };
    let mut machine: Box<dyn soc::Machine> = match fw.chip_id {
        firmware::CHIP_ESP32S3 => {
            let mut m = soc::esp32s3::Esp32s3::new(&rom, flash, board, apps, elf_search, &cli.trace)?;
            m.set_hle_lcd(!cli.no_hle_lcd);
            if let Some(mac) = cli.mac {
                m.set_mac(mac);
            }
            m.set_portal_port(cli.portal_port);
            m.set_net_config(net);
            if let Some(mode) = memcheck_mode {
                m.enable_memcheck(mode, cli.memcheck_suppress.clone());
            }
            Box::new(m)
        }
        firmware::CHIP_ESP32C5 => {
            let mut m = soc::esp32c5::Esp32c5::new(&rom, flash, board, apps, elf_search, &cli.trace)?;
            if frame_board {
                m.set_psram_size(board::trmnl_frame::PSRAM_BYTES);
            }
            if let Some(mac) = cli.mac {
                m.set_mac(mac);
            }
            m.set_portal_port(cli.portal_port);
            m.set_net_config(net);
            if let Some(mode) = memcheck_mode {
                m.enable_memcheck(mode, cli.memcheck_suppress.clone());
            }
            Box::new(m)
        }
        _ => {
            let mut m = soc::esp32c3::Esp32c3::new(&rom, flash, board, apps, elf_search, &cli.trace)?;
            if let Some(mac) = cli.mac {
                m.set_mac(mac);
            }
            m.set_portal_port(cli.portal_port);
            m.set_net_config(net);
            if let Some(mode) = memcheck_mode {
                m.enable_memcheck(mode, cli.memcheck_suppress.clone());
            }
            Box::new(m)
        }
    };

    if let Some(json) = &cli.wifi_networks {
        let nets = sim_control::wifi::parse_networks_str(json).map_err(|e| anyhow::anyhow!("--wifi-networks: {e}"))?;
        machine.set_wifi_networks(&nets);
    }
    if let Some(json) = &cli.ethernet {
        let a = sim_control::ethernet::parse_str(json).map_err(|e| anyhow::anyhow!("--ethernet: {e}"))?;
        machine.set_ethernet(a).map_err(|e| anyhow::anyhow!("--ethernet: {e}"))?;
    }

    if let Some(spec) = &cli.sd_card {
        let op = sd_card_spec(spec);
        let slot =
            machine.board().sd_slot().ok_or_else(|| anyhow::anyhow!("--sd-card: this board has no SD card slot"))?;
        slot.operate(op).map_err(|e| anyhow::anyhow!("--sd-card: {e}"))?;
    }

    let fw_id = savepoint::FirmwareId { name: fw.name.clone(), elf_sha256: fw.elf_sha256 };
    if let Some(sp) = &restore {
        sp.check_compatible(&fw_id, &machine.board().info().name)?;
        if cli.mac.is_some_and(|m| m != sp.soc.mac) {
            eprintln!("trmnl-sim: the save point's MAC replaces --mac");
        }
    }
    let coverage = match &cli.coverage {
        Some(path) => {
            let elfs: Vec<PathBuf> = std::iter::once(elf.clone()).chain(extra_elfs.clone()).collect();
            let data = elfs.iter().map(std::fs::read).collect::<std::io::Result<Vec<_>>>()?;
            machine.set_coverage(coverage::Coverage::new(&data.iter().map(Vec::as_slice).collect::<Vec<_>>())?);
            // DWARF paths are absolute: so is the root.
            let root = cli.coverage_root.as_ref().map(|r| std::fs::canonicalize(r).unwrap_or_else(|_| r.clone()));
            let filter = coverage::PathFilter { root, include: cli.coverage_include.clone() };
            Some(coverage::Reporter::new(elfs, filter, path.clone()))
        }
        None => None,
    };
    let mut faults = sim_api::Faults::default();
    for f in &cli.faults {
        faults = sim_control::faults::merge_faults_str(&faults, f).map_err(|e| anyhow::anyhow!("--faults: {e}"))?;
    }

    let frame_for_shot = frame.clone();
    let (handle, ports) = sim_api::channel(frame);
    let status_for_shot = handle.status.clone();
    let opts = runner::RunnerOptions {
        max_virtual_ns: cli.seconds.map(|s| (s * 1e9) as u64),
        turbo: cli.turbo,
        fast_sleep: cli.fast_sleep,
        echo_console: true,
        profile: cli.profile,
        firmware_name: fw.name.clone(),
        exit_on_halt: cli.headless && cli.control.is_none() && cli.gdb.is_none(),
        gdb_wait: cli.gdb_wait,
        firmware: fw_id,
        restore,
        coverage,
        faults,
        hot_reload: cli.hot_reload.then(|| runner::HotReload::new(firmware.clone(), elf.clone())),
    };
    let mock = mock_trmnl::MockServer::new(panel);
    let status = handle.status.clone();
    mock.set_clock(move || status.lock().sim_time_ns);
    if let Some(p) = &cli.ota_firmware {
        anyhow::ensure!(p.is_file(), "--ota-firmware: {} not found", p.display());
        mock.set_file(mock_trmnl::OTA_FIRMWARE_PATH, mock_trmnl::FileSource::Path(p.clone()));
    }
    if let Some(port) = cli.mock_server {
        let bound = mock.start(port).with_context(|| format!("starting the mock server on port {port}"))?;
        eprintln!("trmnl-sim: mock server on http://{bound}/ (device URL http://10.0.2.2:{})", bound.port());
    }
    if let Some(addr) = cli.control {
        let (bound, _t) = sim_control::serve_with_mock(handle.clone(), addr, Some(mock.clone()))?;
        eprintln!("trmnl-sim: control API on http://{bound}/");
    }
    if let Some(addr) = &cli.gdb {
        let bound = sim_gdb::serve(addr, handle.clone()).with_context(|| format!("--gdb {addr}"))?;
        eprintln!(
            "trmnl-sim: GDB stub on {bound}{} (target remote {bound})",
            if cli.gdb_wait { ", waiting for it" } else { "" }
        );
    }
    eprintln!("trmnl-sim: {} ({} symbols), flash {}", fw.name, fw.symbols.len(), flash_path.display());

    let emu = std::thread::Builder::new()
        .name("emulator".into())
        .stack_size(16 << 20)
        .spawn(move || runner::run(machine, ports, opts))?;

    let halted = if cli.headless {
        emu.join().ok().and_then(|o| o.halted)
    } else {
        #[cfg(feature = "gui")]
        sim_ui::run(
            handle.clone(),
            sim_ui::UiOptions {
                title: format!("TRMNL Simulator — {}", fw.name),
                scale: cli.scale,
                mock: Some(mock.clone()),
                ota_firmware: cli.ota_firmware.clone(),
            },
        )?;
        #[cfg(not(feature = "gui"))]
        anyhow::bail!("built without the `gui` feature: run with --headless");
        #[allow(unreachable_code)]
        handle.send(sim_api::Command::Quit);
        emu.join().ok().and_then(|o| o.halted)
    };
    if let Some(path) = &cli.screenshot {
        let shape = status_for_shot.lock().board.body_shape();
        save_png(&frame_for_shot.lock(), path, cli.screenshot_frame, shape)?;
        eprintln!("screenshot saved to {}", path.display());
    }
    if let Some(msg) = halted {
        eprintln!("trmnl-sim: halted: {msg}");
        std::process::exit(2);
    }
    Ok(())
}

/// `--sd-card`: a size (digits and K/M/G, binary units) for a new card, else an image path.
fn sd_card_spec(spec: &str) -> sim_api::SdCardOperation {
    let path = std::path::Path::new(spec);
    if path.is_dir() {
        return sim_api::SdCardOperation::InsertDir { dir: path.into(), bytes: 256 << 20 };
    }
    if !path.exists() {
        let s = spec.trim().trim_end_matches(['B', 'b']).trim_end_matches('i');
        let (digits, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
        let shift = match unit.to_ascii_uppercase().as_str() {
            "K" => Some(10),
            "" | "M" => Some(20),
            "G" => Some(30),
            _ => None,
        };
        if let (Ok(n), Some(shift)) = (digits.parse::<u64>(), shift) {
            return sim_api::SdCardOperation::InsertBlank { bytes: n << shift };
        }
    }
    sim_api::SdCardOperation::InsertImage(spec.into())
}

/// Write the panel as seen by a viewer (gray: 0 = black ink, 255 = paper; or RGB).
/// The panel as a viewer sees it, or inside the device frame when a bezel color is given.
fn save_png(
    frame: &sim_api::Frame,
    path: &std::path::Path,
    bezel: Option<sim_api::Bezel>,
    shape: sim_api::BodyShape,
) -> Result<()> {
    let (w, h, ch, px) = match bezel {
        Some(bezel) => {
            let (w, h, px) = frame.framed(shape, bezel);
            (w, h, 4, px)
        }
        None => frame.viewer(None),
    };
    std::fs::write(path, sim_control::encode_png_channels(w, h, ch, &px))?;
    Ok(())
}

#[cfg(test)]
mod screenshot_tests {
    use super::*;
    use clap::Parser;

    /// Width, height and PNG color type (0 = grayscale, 6 = RGBA) of what `args` saves.
    fn saved(args: &[&str]) -> (u32, u32, u8) {
        let path = std::env::temp_dir().join(format!("trmnl-sim-shot-{}-{}.png", std::process::id(), args.len()));
        let cli = Cli::parse_from(
            ["trmnl-sim", "--screenshot", path.to_str().unwrap()].into_iter().chain(args.iter().copied()),
        );
        save_png(
            &sim_api::Frame::new(800, 480),
            cli.screenshot.as_ref().unwrap(),
            cli.screenshot_frame,
            sim_api::BodyShape::Chin,
        )
        .unwrap();
        let png = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let be = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap());
        (be(16), be(20), png[25])
    }

    #[test]
    fn sd_card_specs_are_sizes_or_images() {
        use sim_api::SdCardOperation as Op;
        let blank = |s| match sd_card_spec(s) {
            Op::InsertBlank { bytes } => Some(bytes),
            _ => None,
        };
        assert_eq!(blank("256M"), Some(256 << 20));
        assert_eq!(blank("2G"), Some(2 << 30));
        assert_eq!(blank("2GiB"), Some(2 << 30));
        assert_eq!(blank("64"), Some(64 << 20), "MiB by default");
        assert!(matches!(sd_card_spec("cards/frame.img"), Op::InsertImage(p) if p.ends_with("frame.img")));
        assert!(matches!(sd_card_spec("src"), Op::InsertDir { dir, .. } if dir.ends_with("src")));
    }

    #[test]
    fn screenshot_is_the_panel_unless_a_frame_is_asked_for() {
        assert_eq!(saved(&[]), (800, 480, 0));
        assert_eq!(saved(&["--screenshot-frame", "black"]), (848, 566, 6));
        assert!(Cli::try_parse_from(["trmnl-sim", "--screenshot-frame", "black"]).is_err(), "needs --screenshot");
        assert!(Cli::try_parse_from(["trmnl-sim", "--screenshot", "a.png", "--screenshot-frame", "red"]).is_err());
    }
}

#[cfg(all(test, feature = "gui"))]
mod tests {
    /// Each env the release list maps to is a board here, or a build the simulator doesn't have.
    #[test]
    fn release_models_map_to_boards() {
        let envs: Vec<&str> = super::board_envs().into_iter().map(|(e, _)| e).collect();
        for env in sim_ui::release_envs().filter(|e| *e != "TRMNL_X_E1003") {
            assert!(envs.contains(&env), "{env} is not a board");
        }
    }
}

//! A microSD card (SDHC: 512-byte blocks, block addressing) in SPI mode, and the slot that
//! holds it.
//!
//! The protocol is the SD Physical Layer spec's SPI mode as the Arduino `SD` library drives
//! it (framework-arduinoespressif32 libraries/SD/src/sd_diskio.cpp): CMD0 with CS low enters
//! SPI mode; CMD59 turns CRC checking on (the library does, and then checks the CRC16 of
//! every block it reads); CMD8 / CMD58 / ACMD41 / CMD58 bring the card out of idle as an
//! SDHC card; CMD9 (CSD) gives its size; CMD17/18 read and CMD24/25 write blocks, CMD12
//! ends a multiple-block read, the 0xFD token a multiple-block write; CMD13 reads status.
//! A response comes one byte after the command (the library reads up to 8 bytes for it);
//! a read block is `0xFF 0xFE <512 bytes> <CRC16>`; a written block is answered with a data
//! response (0x05 accepted, 0x0B CRC error, 0x0D write error) and a few busy bytes (0x00).
//!
//! The card's blocks are kept sparse (zero where never written). The host side reads and
//! writes its FAT file system (`fatfs`), formats blank cards like a new one (an MBR with one
//! FAT partition at 4 MiB), and loads and exports raw images.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Seek, SeekFrom, Write};

use anyhow::{Context, Result, bail};
use sim_api::SdFile;

use crate::savepoint::{StateReader, StateWriter};

pub const BLOCK: usize = 512;
/// Capacity granularity: the CSD's C_SIZE counts 512 KiB.
const UNIT: u64 = 512 * 1024;
/// Busy bytes (0x00 on MISO) after a block is programmed or a write ends.
const BUSY_BYTES: u32 = 4;
/// ACMD41 calls answered "still initializing" before the card is ready.
const ACMD41_BUSY_POLLS: u8 = 1;
/// Where a freshly formatted card's partition starts (SD cards align it to 4 MiB).
const PARTITION_LBA: u64 = 8192;

/// The card's contents.
#[derive(Clone, Default)]
pub struct SdMedia {
    blocks: u64,
    data: HashMap<u64, Box<[u8; BLOCK]>>,
}

impl SdMedia {
    /// An unformatted card of `bytes` (rounded down to 512 KiB, at least 1 MiB).
    pub fn blank(bytes: u64) -> Self {
        SdMedia { blocks: (bytes / UNIT).max(2) * UNIT / BLOCK as u64, data: HashMap::new() }
    }

    /// A card of `bytes` as one comes new: an MBR with one FAT partition (FAT32 when big
    /// enough, else FAT16), labelled TRMNL.
    pub fn formatted(bytes: u64) -> Result<Self> {
        let mut m = SdMedia::blank(bytes.max(8 << 20));
        let start = PARTITION_LBA.min(m.blocks / 8);
        let count = m.blocks - start;
        let mut mbr = [0u8; BLOCK];
        let entry = &mut mbr[446..462];
        entry[0] = 0x00; // not bootable
        entry[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]); // CHS: use the LBA fields
        entry[4] = if count * BLOCK as u64 >= 512 << 20 { 0x0C } else { 0x06 }; // FAT32 LBA / FAT16
        entry[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
        entry[8..12].copy_from_slice(&(start as u32).to_le_bytes());
        entry[12..16].copy_from_slice(&(count as u32).to_le_bytes());
        mbr[510] = 0x55;
        mbr[511] = 0xAA;
        m.write_block(0, &mbr);
        let fat_type = if entry_type(&mbr) == 0x0C { fatfs::FatType::Fat32 } else { fatfs::FatType::Fat16 };
        let opts = fatfs::FormatVolumeOptions::new().fat_type(fat_type).volume_label(*b"TRMNL      ");
        fatfs::format_volume(Disk::new(&mut m, start, count), opts).context("formatting the card")?;
        Ok(m)
    }

    /// The card as a raw image (a whole-card dump, e.g. from `dd`).
    pub fn from_image(mut r: impl Read, len: u64) -> Result<Self> {
        if len < BLOCK as u64 {
            bail!("an SD card image needs at least one 512-byte block, not {len} bytes");
        }
        let mut m = SdMedia { blocks: len.div_ceil(UNIT) * UNIT / BLOCK as u64, data: HashMap::new() };
        let mut buf = [0u8; BLOCK];
        for lba in 0..len.div_ceil(BLOCK as u64) {
            let n = (len - lba * BLOCK as u64).min(BLOCK as u64) as usize;
            buf.fill(0);
            r.read_exact(&mut buf[..n])?;
            m.write_block(lba, &buf);
        }
        Ok(m)
    }

    /// A new card with a copy of a host directory's tree: `bytes`, or more (twice the
    /// files' size, rounded up to a power of two) when they need it.
    pub fn from_dir(dir: &std::path::Path, bytes: u64) -> Result<Self> {
        fn walk(dir: &std::path::Path, prefix: &str, out: &mut Vec<(String, std::path::PathBuf)>) -> Result<()> {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .with_context(|| format!("reading {}", dir.display()))?
                .collect::<io::Result<_>>()?;
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue; // .DS_Store and the like
                }
                let path = format!("{prefix}/{name}");
                if e.file_type()?.is_dir() {
                    walk(&e.path(), &path, out)?;
                } else {
                    out.push((path, e.path()));
                }
            }
            Ok(())
        }
        let mut files = Vec::new();
        walk(dir, "", &mut files)?;
        let total: u64 = files.iter().map(|(_, p)| std::fs::metadata(p).map_or(0, |m| m.len())).sum();
        let mut m = SdMedia::formatted(bytes.max((2 * total + (16 << 20)).next_power_of_two()))?;
        for (path, host) in files {
            let data = std::fs::read(&host).with_context(|| format!("reading {}", host.display()))?;
            m.write_file(&path, &data)?;
        }
        Ok(m)
    }

    pub fn load(path: &std::path::Path) -> Result<Self> {
        let f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let len = f.metadata()?.len();
        SdMedia::from_image(io::BufReader::with_capacity(1 << 20, f), len)
            .with_context(|| format!("reading {}", path.display()))
    }

    /// Write the whole card out as a raw image.
    pub fn export(&self, mut w: impl Write) -> io::Result<()> {
        let zero = [0u8; BLOCK];
        for lba in 0..self.blocks {
            w.write_all(self.data.get(&lba).map_or(&zero, |b| &**b))?;
        }
        w.flush()
    }

    pub fn bytes(&self) -> u64 {
        self.blocks * BLOCK as u64
    }

    pub fn blocks(&self) -> u64 {
        self.blocks
    }

    pub fn read_block(&self, lba: u64, out: &mut [u8; BLOCK]) {
        match self.data.get(&lba) {
            Some(b) => out.copy_from_slice(&**b),
            None => out.fill(0),
        }
    }

    pub fn write_block(&mut self, lba: u64, data: &[u8; BLOCK]) {
        if lba >= self.blocks {
            return;
        }
        if data.iter().all(|&b| b == 0) {
            self.data.remove(&lba);
        } else {
            self.data.insert(lba, Box::new(*data));
        }
    }

    /// The FAT volume: the first partition of an MBR, or the whole card (a "superfloppy").
    fn volume(&self) -> (u64, u64) {
        let mut b0 = [0u8; BLOCK];
        self.read_block(0, &mut b0);
        let jump = matches!(b0[0], 0xEB | 0xE9);
        if b0[510..512] == [0x55, 0xAA] && !jump && matches!(entry_type(&b0), 0x01 | 0x04 | 0x06 | 0x0B | 0x0C | 0x0E) {
            let start = u32::from_le_bytes(b0[454..458].try_into().unwrap()) as u64;
            let count = u32::from_le_bytes(b0[458..462].try_into().unwrap()) as u64;
            return (start, count.min(self.blocks.saturating_sub(start)));
        }
        (0, self.blocks)
    }

    fn with_fs<T>(&mut self, f: impl FnOnce(&fatfs::FileSystem<Disk<'_>>) -> io::Result<T>) -> Result<T> {
        let (start, count) = self.volume();
        let fs = fatfs::FileSystem::new(Disk::new(self, start, count), fatfs::FsOptions::new())
            .context("the card has no FAT file system")?;
        let out = f(&fs)?;
        fs.unmount()?;
        Ok(out)
    }

    /// Every file and directory, depth first, with paths from the root ("/dir/file.png").
    pub fn list(&mut self) -> Result<Vec<SdFile>> {
        fn walk(dir: &fatfs::Dir<'_, Disk<'_>>, prefix: &str, out: &mut Vec<SdFile>) -> io::Result<()> {
            for e in dir.iter() {
                let e = e?;
                let name = e.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                let path = format!("{prefix}/{name}");
                out.push(SdFile { path: path.clone(), size: e.len(), dir: e.is_dir() });
                if e.is_dir() {
                    walk(&e.to_dir(), &path, out)?;
                }
            }
            Ok(())
        }
        self.with_fs(|fs| {
            let mut out = Vec::new();
            walk(&fs.root_dir(), "", &mut out)?;
            Ok(out)
        })
    }

    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>> {
        let p = fat_path(path)?;
        self.with_fs(|fs| {
            let mut data = Vec::new();
            fs.root_dir().open_file(&p)?.read_to_end(&mut data)?;
            Ok(data)
        })
        .with_context(|| format!("reading {path}"))
    }

    /// Create or replace a file, and the directories on its way.
    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<()> {
        let p = fat_path(path)?;
        self.with_fs(|fs| {
            let root = fs.root_dir();
            let mut parts: Vec<&str> = p.split('/').collect();
            parts.pop();
            let mut dir = String::new();
            for part in parts {
                dir = if dir.is_empty() { part.to_string() } else { format!("{dir}/{part}") };
                root.create_dir(&dir)?;
            }
            let mut f = root.create_file(&p)?;
            f.truncate()?;
            f.write_all(data)?;
            f.flush()
        })
        .with_context(|| format!("writing {path}"))
    }

    /// Delete a file or an empty directory.
    pub fn remove(&mut self, path: &str) -> Result<()> {
        let p = fat_path(path)?;
        self.with_fs(|fs| fs.root_dir().remove(&p)).with_context(|| format!("deleting {path}"))
    }

    fn save_state(&self, w: &mut StateWriter) {
        w.u64(self.blocks);
        let mut lbas: Vec<u64> = self.data.keys().copied().collect();
        lbas.sort_unstable();
        w.u64(lbas.len() as u64);
        for lba in lbas {
            w.u64(lba);
            w.bytes(&self.data[&lba][..]);
        }
    }

    fn restore_state(r: &mut StateReader) -> Result<Self> {
        let mut m = SdMedia { blocks: r.u64()?, data: HashMap::new() };
        for _ in 0..r.u64()? {
            let lba = r.u64()?;
            let b: &[u8; BLOCK] = r.bytes()?.try_into().context("SD card block size")?;
            m.write_block(lba, b);
        }
        Ok(m)
    }
}

fn entry_type(mbr: &[u8; BLOCK]) -> u8 {
    mbr[446 + 4]
}

/// A path as `fatfs` takes it: relative to the root, '/'-separated, without empty parts.
fn fat_path(path: &str) -> Result<String> {
    let p: Vec<&str> = path.split(['/', '\\']).filter(|s| !s.is_empty() && *s != ".").collect();
    if p.is_empty() || p.contains(&"..") {
        bail!("{path:?} is not a file path on the card");
    }
    Ok(p.join("/"))
}

/// A byte view of part of the card, for `fatfs`.
struct Disk<'a> {
    media: &'a mut SdMedia,
    start: u64,
    len: u64,
    pos: u64,
}

impl<'a> Disk<'a> {
    fn new(media: &'a mut SdMedia, start_lba: u64, blocks: u64) -> Self {
        Disk { media, start: start_lba * BLOCK as u64, len: blocks * BLOCK as u64, pos: 0 }
    }
}

impl Read for Disk<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = (buf.len() as u64).min(self.len.saturating_sub(self.pos)) as usize;
        let mut done = 0;
        let mut block = [0u8; BLOCK];
        while done < n {
            let at = self.start + self.pos + done as u64;
            let off = (at % BLOCK as u64) as usize;
            let k = (BLOCK - off).min(n - done);
            self.media.read_block(at / BLOCK as u64, &mut block);
            buf[done..done + k].copy_from_slice(&block[off..off + k]);
            done += k;
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl Write for Disk<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = (buf.len() as u64).min(self.len.saturating_sub(self.pos)) as usize;
        if n == 0 && !buf.is_empty() {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "past the end of the card"));
        }
        let mut done = 0;
        let mut block = [0u8; BLOCK];
        while done < n {
            let at = self.start + self.pos + done as u64;
            let (lba, off) = (at / BLOCK as u64, (at % BLOCK as u64) as usize);
            let k = (BLOCK - off).min(n - done);
            self.media.read_block(lba, &mut block);
            block[off..off + k].copy_from_slice(&buf[done..done + k]);
            self.media.write_block(lba, &block);
            done += k;
        }
        self.pos += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for Disk<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
            SeekFrom::End(d) => self.len as i128 + d as i128,
        };
        if pos < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"));
        }
        self.pos = pos as u64;
        Ok(self.pos)
    }
}

/// What the card does with the bytes it receives next.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Rx {
    /// Waiting for a command (a byte 0b01xx_xxxx starts one).
    Command,
    /// After CMD24/CMD25: waiting for a data token (0xFE single, 0xFC/0xFD multiple).
    WriteToken { multi: bool },
    /// Receiving a block and its CRC.
    WriteData { multi: bool },
}

/// The card's SPI side.
#[derive(Clone)]
pub struct SdCard {
    pub media: SdMedia,
    /// Writes are refused (the CSD's TMP_WRITE_PROTECT set): a fault.
    pub write_protected: bool,
    /// The card answers nothing (MISO stays high): a fault.
    pub unresponsive: bool,
    spi_mode: bool,
    /// Out of the idle state (ACMD41 done).
    ready: bool,
    acmd41_polls: u8,
    app_cmd: bool,
    crc_on: bool,
    cmd: Vec<u8>,
    rx: Rx,
    data: Vec<u8>,
    out: VecDeque<u8>,
    busy: u32,
    /// CMD18: the next block to send.
    read_next: Option<u64>,
    write_lba: u64,
    /// Blocks written by the last CMD25 (ACMD22).
    written: u32,
    /// R2's status byte (WP violation, out of range), cleared by CMD13.
    status: u8,
    /// Blocks read and written by the firmware.
    pub reads: u64,
    pub writes: u64,
}

impl SdCard {
    pub fn new(media: SdMedia) -> Self {
        SdCard {
            media,
            write_protected: false,
            unresponsive: false,
            spi_mode: false,
            ready: false,
            acmd41_polls: 0,
            app_cmd: false,
            crc_on: false,
            cmd: Vec::with_capacity(6),
            rx: Rx::Command,
            data: Vec::new(),
            out: VecDeque::new(),
            busy: 0,
            read_next: None,
            write_lba: 0,
            written: 0,
            status: 0,
            reads: 0,
            writes: 0,
        }
    }

    /// Power-on: back in SD mode, contents kept.
    pub fn power_on(&mut self) {
        let media = std::mem::take(&mut self.media);
        let (wp, dead) = (self.write_protected, self.unresponsive);
        *self = SdCard { write_protected: wp, unresponsive: dead, ..SdCard::new(media) };
    }

    /// CS went high: the card stops listening (a half-sent command or block is dropped) and
    /// stops driving MISO; programming a block (busy) goes on.
    pub fn deselect(&mut self) {
        self.cmd.clear();
        self.out.clear();
        self.rx = Rx::Command;
        self.read_next = None;
    }

    /// Bytes clocked while CS is low: `mosi` out (0xFF past its end), MISO back.
    pub fn spi(&mut self, mosi: &[u8], miso_len: usize) -> Vec<u8> {
        let n = mosi.len().max(miso_len);
        let mut miso = Vec::with_capacity(miso_len);
        for i in 0..n {
            let o = self.clock(mosi.get(i).copied().unwrap_or(0xFF));
            if i < miso_len {
                miso.push(o);
            }
        }
        miso
    }

    fn clock(&mut self, b: u8) -> u8 {
        if self.unresponsive {
            return 0xFF;
        }
        if self.out.is_empty()
            && let Some(lba) = self.read_next
        {
            self.queue_block(lba);
            self.read_next = Some(lba + 1);
        }
        let o = match self.out.pop_front() {
            Some(o) => o,
            None if self.busy > 0 && self.rx == Rx::Command => {
                self.busy -= 1;
                0x00
            }
            None => 0xFF,
        };
        self.receive(b);
        o
    }

    fn receive(&mut self, b: u8) {
        match self.rx {
            Rx::Command => {
                if self.cmd.is_empty() && b & 0xC0 != 0x40 {
                    return;
                }
                self.cmd.push(b);
                if self.cmd.len() == 6 {
                    let cmd: [u8; 6] = self.cmd[..].try_into().unwrap();
                    self.cmd.clear();
                    self.command(cmd);
                }
            }
            Rx::WriteToken { multi } => match b {
                0xFE if !multi => self.start_block(false),
                0xFC if multi => self.start_block(true),
                0xFD if multi => {
                    // Stop Tran: the card is busy a moment, then idle.
                    self.rx = Rx::Command;
                    self.busy += BUSY_BYTES;
                }
                _ => {}
            },
            Rx::WriteData { multi } => {
                self.data.push(b);
                if self.data.len() == BLOCK + 2 {
                    self.end_block(multi);
                }
            }
        }
    }

    fn start_block(&mut self, multi: bool) {
        self.data.clear();
        self.rx = Rx::WriteData { multi };
    }

    fn end_block(&mut self, multi: bool) {
        let block: [u8; BLOCK] = self.data[..BLOCK].try_into().unwrap();
        let crc = u16::from_be_bytes([self.data[BLOCK], self.data[BLOCK + 1]]);
        let response = if self.crc_on && crc != crc16(&block) {
            0x0B
        } else if self.write_protected {
            self.status |= 0x20; // WP violation
            0x0D
        } else if self.write_lba >= self.media.blocks() {
            self.status |= 0x80; // out of range
            0x0D
        } else {
            self.media.write_block(self.write_lba, &block);
            self.writes += 1;
            self.write_lba += 1;
            self.written += 1;
            0x05
        };
        self.out.push_back(response);
        self.busy += BUSY_BYTES;
        self.rx = if multi && response == 0x05 { Rx::WriteToken { multi } } else { Rx::Command };
    }

    fn command(&mut self, c: [u8; 6]) {
        let idx = c[0] & 0x3F;
        let arg = u32::from_be_bytes([c[1], c[2], c[3], c[4]]);
        // In SD mode, the card only takes CMD0 (with CS low, it switches to SPI mode).
        if !self.spi_mode && idx != 0 {
            return;
        }
        let acmd = std::mem::take(&mut self.app_cmd);
        let idle = !self.ready as u8;
        // CMD0 and CMD8 always carry a valid CRC; the others once CMD59 turned checking on.
        if (self.crc_on || idx == 0 || idx == 8) && crc7(&c[..5]) << 1 | 1 != c[5] {
            return self.respond(idle | 0x08, &[]);
        }
        let in_range = |lba: u32| (lba as u64) < self.media.blocks();
        match (acmd, idx) {
            (_, 0) => {
                self.power_on();
                self.spi_mode = true;
                self.respond(0x01, &[]);
            }
            (_, 8) => self.respond(idle, &[0, 0, (arg >> 8) as u8 & 0x0F, arg as u8]),
            (_, 58) => {
                let ocr = 0x00FF_8000u32 | (self.ready as u32) << 31 | (self.ready as u32) << 30;
                self.respond(idle, &ocr.to_be_bytes());
            }
            (_, 59) => {
                self.crc_on = arg & 1 != 0;
                self.respond(idle, &[]);
            }
            (_, 55) => {
                self.app_cmd = true;
                self.respond(idle, &[]);
            }
            (true, 41) => {
                // An SDHC card only leaves the idle state for a host that supports it (HCS).
                if arg & 1 << 30 != 0 {
                    self.acmd41_polls += 1;
                    self.ready = self.acmd41_polls > ACMD41_BUSY_POLLS;
                }
                self.respond(!self.ready as u8, &[]);
            }
            _ if !self.ready => self.respond(0x05, &[]), // illegal before initialization
            (true, 22) => {
                self.respond(0, &[]);
                self.queue_data(&self.written.to_be_bytes());
            }
            (true, 23) | (true, 42) => self.respond(0, &[]),
            (false, 9) => {
                self.respond(0, &[]);
                self.queue_data(&self.csd());
            }
            (false, 10) => {
                self.respond(0, &[]);
                self.queue_data(&cid());
            }
            (false, 12) => {
                // Stop a multiple-block read: the data in flight is cut (not a block read),
                // then R1b.
                if self.read_next.take().is_some() && !self.out.is_empty() {
                    self.reads -= 1;
                }
                self.out.clear();
                self.respond(0, &[]);
                self.busy += 1;
            }
            (false, 13) => {
                let status = std::mem::take(&mut self.status);
                self.respond(0, &[status]);
            }
            (false, 16) => self.respond(if arg == BLOCK as u32 { 0 } else { 0x40 }, &[]),
            (false, 17) | (false, 18) if !in_range(arg) => self.respond(0x40, &[]),
            (false, 17) => {
                self.respond(0, &[]);
                self.queue_block(arg as u64);
            }
            (false, 18) => {
                self.respond(0, &[]);
                self.queue_block(arg as u64);
                self.read_next = Some(arg as u64 + 1);
            }
            (false, 24) | (false, 25) if !in_range(arg) => self.respond(0x40, &[]),
            (false, 24) | (false, 25) => {
                self.respond(0, &[]);
                self.write_lba = arg as u64;
                self.written = 0;
                self.rx = Rx::WriteToken { multi: idx == 25 };
            }
            _ => self.respond(0x04, &[]), // illegal command
        }
    }

    /// R1 (and what follows it) after one byte of 0xFF (N_CR).
    fn respond(&mut self, r1: u8, rest: &[u8]) {
        self.out.push_back(0xFF);
        self.out.push_back(r1);
        self.out.extend(rest);
    }

    /// A data block: a gap, the start token, the data, its CRC16.
    fn queue_data(&mut self, data: &[u8]) {
        self.out.extend([0xFF, 0xFE]);
        self.out.extend(data);
        self.out.extend(crc16(data).to_be_bytes());
    }

    fn queue_block(&mut self, lba: u64) {
        if lba >= self.media.blocks() {
            // Data error token: out of range.
            self.out.extend([0xFF, 0x08]);
            self.read_next = None;
            return;
        }
        let mut b = [0u8; BLOCK];
        self.media.read_block(lba, &mut b);
        self.reads += 1;
        self.queue_data(&b);
    }

    /// CSD version 2.0 (SDHC): the capacity in C_SIZE (512 KiB units), 25 MHz, 512-byte
    /// blocks, TMP_WRITE_PROTECT while write protected.
    fn csd(&self) -> [u8; 16] {
        let c_size = (self.media.bytes() / UNIT - 1) as u32;
        let mut csd = [
            0x40,
            0x0E,
            0x00,
            0x32,
            0x5B,
            0x59,
            0x00,
            (c_size >> 16) as u8 & 0x3F,
            (c_size >> 8) as u8,
            c_size as u8,
            0x7F,
            0x80,
            0x0A,
            0x40,
            if self.write_protected { 0x10 } else { 0x00 },
            0,
        ];
        csd[15] = crc7(&csd[..15]) << 1 | 1;
        csd
    }

    fn save_state(&self, w: &mut StateWriter, powered: bool) {
        w.section(|w| self.media.save_state(w));
        if powered {
            w.bool(self.spi_mode);
            w.bool(self.ready);
            w.bool(self.crc_on);
            w.u64(self.busy as u64);
        }
    }

    fn restore_state(r: &mut StateReader, powered: bool) -> Result<Self> {
        let mut card = SdCard::new(r.section(SdMedia::restore_state)?);
        if powered {
            card.spi_mode = r.bool()?;
            card.ready = r.bool()?;
            card.acmd41_polls = ACMD41_BUSY_POLLS + card.ready as u8;
            card.crc_on = r.bool()?;
            card.busy = r.u64()? as u32;
        }
        Ok(card)
    }
}

/// CID: a made-up manufacturer, product "TRMSD", revision 1.0, made 2026-12.
fn cid() -> [u8; 16] {
    let mut cid = [0x02, b'T', b'S', b'T', b'R', b'M', b'S', b'D', 0x10, 0, 0, 0, 1, 0x01, 0xAC, 0];
    cid[15] = crc7(&cid[..15]) << 1 | 1;
    cid
}

/// CRC7 (x^7 + x^3 + 1) of commands and registers.
pub fn crc7(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &byte in data {
        for i in (0..8).rev() {
            let bit = (byte >> i & 1) ^ (crc >> 6 & 1);
            crc = (crc << 1) & 0x7F;
            if bit != 0 {
                crc ^= 0x09;
            }
        }
    }
    crc
}

/// CRC16-CCITT (x^16 + x^12 + x^5 + 1, initial 0) of data blocks.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &byte in data {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { crc << 1 ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

/// A card slot: maybe a card, and the faults that apply to whatever card is in it.
#[derive(Default)]
pub struct SdSlot {
    pub card: Option<SdCard>,
    write_protected: bool,
    unresponsive: bool,
}

impl SdSlot {
    pub fn insert(&mut self, media: SdMedia) {
        let mut card = SdCard::new(media);
        card.write_protected = self.write_protected;
        card.unresponsive = self.unresponsive;
        self.card = Some(card);
    }

    pub fn eject(&mut self) -> Option<SdMedia> {
        self.card.take().map(|c| c.media)
    }

    pub fn set_faults(&mut self, write_protected: bool, unresponsive: bool) {
        (self.write_protected, self.unresponsive) = (write_protected, unresponsive);
        if let Some(c) = &mut self.card {
            c.write_protected = write_protected;
            c.unresponsive = unresponsive;
        }
    }

    pub fn status(&self) -> sim_api::SdCardStatus {
        sim_api::SdCardStatus {
            inserted: self.card.is_some(),
            bytes: self.card.as_ref().map_or(0, |c| c.media.bytes()),
            reads: self.card.as_ref().map_or(0, |c| c.reads),
            writes: self.card.as_ref().map_or(0, |c| c.writes),
        }
    }

    /// The card's media for host-side access.
    pub fn media(&mut self) -> Result<&mut SdMedia> {
        match &mut self.card {
            Some(c) => Ok(&mut c.media),
            None => bail!("no card in the slot"),
        }
    }

    /// A save point: a battery pull keeps the card's contents but not its protocol state.
    pub fn save_state(&self, w: &mut StateWriter, powered: bool) {
        w.bool(self.card.is_some());
        if let Some(c) = &self.card {
            c.save_state(w, powered);
        }
    }

    pub fn restore_state(&mut self, r: &mut StateReader, powered: bool) -> Result<()> {
        self.card = if r.bool()? { Some(SdCard::restore_state(r, powered)?) } else { None };
        self.set_faults(self.write_protected, self.unresponsive);
        Ok(())
    }

    /// Carry out a host-side operation (control API, window).
    pub fn operate(&mut self, op: sim_api::SdCardOperation) -> Result<sim_api::SdCardReply, String> {
        use sim_api::{SdCardOperation as Op, SdCardReply as Reply};
        let r: Result<Reply> = (|| {
            Ok(match op {
                Op::InsertBlank { bytes } => {
                    self.insert(SdMedia::formatted(bytes)?);
                    Reply::Done
                }
                Op::InsertImage(path) => {
                    self.insert(SdMedia::load(&path)?);
                    Reply::Done
                }
                Op::InsertDir { dir, bytes } => {
                    self.insert(SdMedia::from_dir(&dir, bytes)?);
                    Reply::Done
                }
                Op::Eject => {
                    self.eject();
                    Reply::Done
                }
                Op::List => Reply::Files(self.media()?.list()?),
                Op::ReadFile(path) => Reply::Data(self.media()?.read_file(&path)?),
                Op::WriteFile(path, data) => {
                    self.media()?.write_file(&path, &data)?;
                    Reply::Done
                }
                Op::Remove(path) => {
                    self.media()?.remove(&path)?;
                    Reply::Done
                }
                Op::Export(path) => {
                    let media = self.media()?;
                    let f = std::fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
                    media.export(io::BufWriter::with_capacity(1 << 20, f))?;
                    Reply::Done
                }
            })
        })();
        r.map_err(|e| format!("{e:#}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The host side of sd_diskio.cpp, byte for byte: what the Arduino SD library sends and
    /// how it reads the answers.
    struct Host<'a> {
        card: &'a mut SdCard,
        crc: bool,
    }

    impl Host<'_> {
        fn xfer(&mut self, b: u8) -> u8 {
            self.card.spi(&[b], 1)[0]
        }

        fn write(&mut self, bytes: &[u8]) {
            self.card.spi(bytes, 0);
        }

        /// sdWait: clock 0xFF until MISO isn't 0 (busy).
        fn wait(&mut self) -> bool {
            (0..100).any(|_| self.xfer(0xFF) != 0)
        }

        /// sdCommand: the packet, then up to 9 bytes for R1.
        fn command(&mut self, cmd: u8, arg: u32) -> u8 {
            let mut p = [cmd | 0x40, (arg >> 24) as u8, (arg >> 16) as u8, (arg >> 8) as u8, arg as u8, 0x01, 0xFF];
            if self.crc || cmd == 0 || cmd == 8 {
                p[5] = crc7(&p[..5]) << 1 | 1;
            }
            self.write(&p[..if cmd == 12 { 7 } else { 6 }]);
            let mut token = 0xFF;
            for _ in 0..9 {
                token = self.xfer(0xFF);
                if token & 0x80 == 0 {
                    break;
                }
            }
            token
        }

        fn acmd(&mut self, cmd: u8, arg: u32) -> u8 {
            let t = self.command(55, 0);
            self.card.deselect();
            if t > 1 {
                return t;
            }
            self.wait();
            self.command(cmd, arg)
        }

        fn transaction(&mut self, cmd: u8, arg: u32) -> u8 {
            self.wait();
            let t = self.command(cmd, arg);
            self.card.deselect();
            t
        }

        fn read32(&mut self) -> u32 {
            u32::from_be_bytes([0; 4].map(|_| self.xfer(0xFF)))
        }

        /// sdReadBytes: wait for the 0xFE token, the data, the CRC (checked).
        fn read_data(&mut self, n: usize) -> Option<Vec<u8>> {
            let token = (0..100).map(|_| self.xfer(0xFF)).find(|&t| t != 0xFF)?;
            if token != 0xFE {
                return None;
            }
            let data = self.card.spi(&[], n);
            let crc = u16::from_be_bytes([self.xfer(0xFF), self.xfer(0xFF)]);
            (crc == crc16(&data)).then_some(data)
        }

        /// ff_sd_initialize, for an SDHC card.
        fn init(&mut self) -> u64 {
            self.write(&[0xFF; 20]); // CS high in the library; the card ignores it
            assert_eq!(self.command(0, 0), 1, "GO_IDLE_STATE");
            self.card.deselect();
            assert_eq!(self.transaction(59, 1), 1, "CRC_ON_OFF");
            self.crc = true;
            self.wait();
            assert_eq!(self.command(8, 0x1AA), 1, "SEND_IF_COND");
            assert_eq!(self.read32() & 0xFFF, 0x1AA);
            self.card.deselect();
            self.wait();
            assert_eq!(self.command(58, 0), 1);
            assert_ne!(self.read32() & 1 << 20, 0, "3.3 V");
            self.card.deselect();
            let mut polls = 0;
            loop {
                self.wait();
                let t = self.acmd(41, 0x4010_0000);
                self.card.deselect();
                polls += 1;
                if t != 1 {
                    assert_eq!(t, 0, "APP_OP_COND");
                    break;
                }
                assert!(polls < 10);
            }
            self.wait();
            assert_eq!(self.command(58, 0), 0);
            assert_ne!(self.read32() & 1 << 30, 0, "SDHC");
            self.card.deselect();
            self.wait();
            assert_eq!(self.acmd(42, 0), 0, "APP_CLR_CARD_DETECT");
            self.card.deselect();
            // sdGetSectorsCount
            self.wait();
            assert_eq!(self.command(9, 0), 0);
            let csd = self.read_data(16).expect("CSD");
            self.card.deselect();
            assert_eq!(csd[0] >> 6, 1, "CSD 2.0");
            ((((csd[7] & 0x3F) as u64) << 16 | (csd[8] as u64) << 8 | csd[9] as u64) + 1) << 10
        }

        fn read_sector(&mut self, lba: u32) -> Vec<u8> {
            self.wait();
            assert_eq!(self.command(17, lba), 0);
            let d = self.read_data(512).expect("block");
            self.card.deselect();
            d
        }

        fn read_sectors(&mut self, lba: u32, count: usize) -> Vec<u8> {
            self.wait();
            assert_eq!(self.command(18, lba), 0);
            let mut out = Vec::new();
            for _ in 0..count {
                out.extend(self.read_data(512).expect("block"));
            }
            assert_eq!(self.command(12, 0), 0, "STOP_TRANSMISSION");
            self.card.deselect();
            out
        }

        /// sdWriteBytes: the token, the block, its CRC; the data response.
        fn write_block(&mut self, token: u8, data: &[u8]) -> u8 {
            assert!(self.wait());
            self.write(&[token]);
            self.write(data);
            self.write(&crc16(data).to_be_bytes());
            self.xfer(0xFF) & 0x1F
        }

        fn write_sector(&mut self, lba: u32, data: &[u8]) -> bool {
            self.wait();
            assert_eq!(self.command(24, lba), 0);
            let token = self.write_block(0xFE, data);
            self.card.deselect();
            self.wait();
            let ok = self.command(13, 0) == 0 && self.xfer(0xFF) == 0;
            self.card.deselect();
            token == 0x05 && ok
        }

        fn write_sectors(&mut self, lba: u32, blocks: &[Vec<u8>]) -> bool {
            assert_eq!(self.transaction_acmd(23, blocks.len() as u32), 0);
            self.wait();
            assert_eq!(self.command(25, lba), 0);
            for b in blocks {
                if self.write_block(0xFC, b) != 0x05 {
                    return false;
                }
            }
            assert!(self.wait());
            self.write(&[0xFD]); // sdStop
            self.card.deselect();
            self.wait();
            let ok = self.command(13, 0) == 0 && self.xfer(0xFF) == 0;
            self.card.deselect();
            ok
        }

        fn transaction_acmd(&mut self, cmd: u8, arg: u32) -> u8 {
            self.wait();
            let t = self.acmd(cmd, arg);
            self.card.deselect();
            t
        }
    }

    fn block(seed: u8) -> Vec<u8> {
        (0..512).map(|i| (i as u8).wrapping_mul(seed) ^ seed).collect()
    }

    #[test]
    fn the_arduino_sd_library_initializes_reads_and_writes_it() {
        let mut card = SdCard::new(SdMedia::blank(64 << 20));
        let mut host = Host { card: &mut card, crc: false };
        assert_eq!(host.init(), (64 << 20) / 512);
        assert_eq!(host.read_sector(5), vec![0; 512], "never written");
        assert!(host.write_sector(5, &block(3)));
        assert_eq!(host.read_sector(5), block(3));
        let blocks: Vec<Vec<u8>> = (10..14).map(block).collect();
        assert!(host.write_sectors(100, &blocks));
        assert_eq!(host.read_sectors(100, 4), blocks.concat());
        // ACMD22 after the multiple write: blocks written.
        host.wait();
        assert_eq!(host.acmd(22, 0), 0);
        assert_eq!(host.read_data(4), Some(4u32.to_be_bytes().to_vec()));
        host.card.deselect();
        assert_eq!((card.reads, card.writes), (1 + 1 + 4, 5), "blocks read and written");
    }

    #[test]
    fn errors_come_back_as_the_spec_says() {
        let mut card = SdCard::new(SdMedia::blank(4 << 20));
        let mut host = Host { card: &mut card, crc: false };
        // Before CMD0 the card is in SD mode: nothing answers.
        assert_eq!(host.command(17, 0), 0xFF);
        host.init();
        // A bad command CRC with checking on.
        host.wait();
        host.write(&[0x40 | 17, 0, 0, 0, 0, 0x01]);
        let r1 = (0..9).map(|_| host.xfer(0xFF)).find(|t| t & 0x80 == 0);
        assert_eq!(r1, Some(0x08), "COM_CRC");
        host.card.deselect();
        // Past the end.
        assert_eq!(host.transaction(17, 1 << 20), 0x40);
        // A block with a bad CRC is refused.
        host.wait();
        assert_eq!(host.command(24, 1), 0);
        host.wait();
        host.write(&[0xFE]);
        host.write(&block(1));
        host.write(&[0, 0]);
        assert_eq!(host.xfer(0xFF) & 0x1F, 0x0B);
        host.card.deselect();
        // Write protected: write error, and the status says why.
        host.card.write_protected = true;
        assert!(!host.write_sector(1, &block(1)));
        assert_eq!(host.read_sector(1), vec![0; 512]);
        // Unresponsive: MISO stays high.
        host.card.unresponsive = true;
        assert_eq!(host.command(13, 0), 0xFF);
    }

    #[test]
    fn a_new_card_has_a_fat_partition_the_host_can_fill() {
        let mut m = SdMedia::formatted(64 << 20).unwrap();
        let mut b0 = [0u8; BLOCK];
        m.read_block(0, &mut b0);
        assert_eq!(b0[510..], [0x55, 0xAA], "MBR");
        assert_eq!(m.volume().0, PARTITION_LBA);
        assert!(m.list().unwrap().is_empty());
        m.write_file("/images/plugin one.png", b"png!").unwrap();
        m.write_file("notes.txt", b"hello").unwrap();
        let files = m.list().unwrap();
        let paths: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.size, f.dir)).collect();
        assert!(paths.contains(&("/images", 0, true)), "{paths:?}");
        assert!(paths.contains(&("/images/plugin one.png", 4, false)), "{paths:?}");
        assert_eq!(m.read_file("/notes.txt").unwrap(), b"hello");
        m.write_file("/notes.txt", b"hi").unwrap();
        assert_eq!(m.read_file("notes.txt").unwrap(), b"hi", "replaced");
        m.remove("/notes.txt").unwrap();
        assert!(m.read_file("/notes.txt").is_err());
        assert!(m.write_file("/../x", b"").is_err());
        // Round trip through a raw image.
        let mut img = Vec::new();
        m.export(&mut img).unwrap();
        assert_eq!(img.len() as u64, m.bytes());
        let mut back = SdMedia::from_image(&img[..], img.len() as u64).unwrap();
        assert_eq!(back.read_file("/images/plugin one.png").unwrap(), b"png!");
        assert!(back.data.len() < 200, "sparse: {} blocks stored", back.data.len());
    }

    #[test]
    fn the_firmware_sees_files_the_host_wrote() {
        let mut media = SdMedia::formatted(16 << 20).unwrap();
        media.write_file("/hello.txt", b"from the host").unwrap();
        let (start, _) = media.volume();
        let mut card = SdCard::new(media);
        let mut host = Host { card: &mut card, crc: false };
        host.init();
        // The partition's boot sector, as the firmware's FatFs reads it.
        let vbr = host.read_sector(start as u32);
        assert_eq!(&vbr[510..], &[0x55, 0xAA]);
        assert_eq!(&vbr[0x2B..0x36], b"TRMNL      ", "FAT16 volume label");
    }

    #[test]
    fn slot_operations_and_save_points() {
        use sim_api::{SdCardOperation as Op, SdCardReply as Reply};
        let mut slot = SdSlot::default();
        assert!(slot.operate(Op::List).is_err(), "no card");
        slot.operate(Op::InsertBlank { bytes: 32 << 20 }).unwrap();
        slot.operate(Op::WriteFile("/a.bin".into(), vec![7; 3000])).unwrap();
        let mut w = StateWriter::default();
        slot.save_state(&mut w, false);
        let bytes = w.into_bytes();
        let mut back = SdSlot::default();
        back.restore_state(&mut StateReader::new(&bytes), false).unwrap();
        match back.operate(Op::ReadFile("/a.bin".into())) {
            Ok(Reply::Data(d)) => assert_eq!(d, vec![7; 3000]),
            other => panic!("{other:?}"),
        }
        assert_eq!(back.status().bytes, 32 << 20);
        back.operate(Op::Eject).unwrap();
        assert!(!back.status().inserted);
    }

    #[test]
    fn a_host_directory_becomes_a_card_big_enough_for_it() {
        let dir = std::env::temp_dir().join(format!("sd-dir-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("images/2026")).unwrap();
        std::fs::write(dir.join("config.json"), b"{}").unwrap();
        std::fs::write(dir.join("images/2026/photo.bmp"), vec![1u8; 40 << 20]).unwrap();
        std::fs::write(dir.join(".DS_Store"), b"x").unwrap();
        let mut m = SdMedia::from_dir(&dir, 32 << 20).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(m.bytes(), 128 << 20, "2 x 40 MiB + 16 MiB, rounded up");
        let paths: Vec<_> = m.list().unwrap().into_iter().filter(|f| !f.dir).map(|f| f.path).collect();
        assert_eq!(paths, ["/config.json", "/images/2026/photo.bmp"]);
        assert_eq!(m.read_file("/images/2026/photo.bmp").unwrap().len(), 40 << 20);
    }

    #[test]
    fn crcs_match_the_spec_examples() {
        // CMD0 and CMD8(0x1AA) as every SD guide gives them.
        assert_eq!(crc7(&[0x40, 0, 0, 0, 0]) << 1 | 1, 0x95);
        assert_eq!(crc7(&[0x48, 0, 0, 0x01, 0xAA]) << 1 | 1, 0x87);
        // 512 bytes of 0xFF.
        assert_eq!(crc16(&[0xFF; 512]), 0x7FA1);
    }
}

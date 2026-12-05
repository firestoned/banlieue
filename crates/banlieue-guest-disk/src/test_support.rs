// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Fixtures shared by the unit tests of this crate and of the helpers that
//! link it (the `test-support` feature, turned on only by their
//! `[dev-dependencies]`): whole GPT disks and ext4 superblocks in memory, a
//! guest's `/dev` and `/sys/class/block` in a temporary directory, a
//! recording [`System`](crate::system::System), and a ready-made grow
//! scenario ([`Volume`]) on any disk name.

use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;

use crate::log::Log;

/// A [`Log`] the test reads back.
#[derive(Debug, Default, Clone)]
pub struct Recorded(pub Vec<String>);

impl Log for Recorded {
    fn info(&mut self, message: &str) {
        self.0.push(message.to_string());
    }
}

impl Recorded {
    /// Every line, joined by newlines.
    #[must_use]
    pub fn text(&self) -> String {
        self.0.join("\n")
    }
}

/// Partition entries in a test GPT.
pub const TEST_NUM_ENTRIES: u32 = 128;
/// Bytes per partition entry in a test GPT.
pub const TEST_ENTRY_SIZE: u32 = 128;

/// A whole disk image with a protective MBR, a primary GPT at LBA 1 (array
/// at LBA 2) and the backup at the end, holding `parts` (first, last LBA),
/// numbered from 1 in order.
pub fn gpt_disk(sector_size: usize, disk_sectors: u64, parts: &[(u64, u64)]) -> Vec<u8> {
    use crate::crc32::crc32;
    let ss = sector_size;
    let mut disk = vec![0u8; ss * disk_sectors as usize];
    // Protective MBR.
    disk[446 + 4] = 0xEE;
    disk[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    let mbr_size = u32::try_from(disk_sectors - 1).unwrap_or(u32::MAX);
    disk[446 + 12..446 + 16].copy_from_slice(&mbr_size.to_le_bytes());
    disk[510] = 0x55;
    disk[511] = 0xAA;

    let entries_len = (TEST_NUM_ENTRIES * TEST_ENTRY_SIZE) as usize;
    let entries_sectors = entries_len.div_ceil(ss) as u64;
    let mut entries = vec![0u8; entries_len];
    for (i, (first, last)) in parts.iter().enumerate() {
        let e = &mut entries[i * TEST_ENTRY_SIZE as usize..(i + 1) * TEST_ENTRY_SIZE as usize];
        e[0] = 0xAF; // any non-zero type GUID
        e[16] = u8::try_from(i + 1).expect("few parts"); // unique GUID
        e[32..40].copy_from_slice(&first.to_le_bytes());
        e[40..48].copy_from_slice(&last.to_le_bytes());
    }
    let entries_crc = crc32(&entries);
    let last_lba = disk_sectors - 1;
    let backup_entries = last_lba - entries_sectors;
    let first_usable = 2 + entries_sectors;
    let last_usable = backup_entries - 1;

    let header = |my: u64, alt: u64, entries_lba: u64| -> Vec<u8> {
        let mut h = vec![0u8; 92];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&my.to_le_bytes());
        h[32..40].copy_from_slice(&alt.to_le_bytes());
        h[40..48].copy_from_slice(&first_usable.to_le_bytes());
        h[48..56].copy_from_slice(&last_usable.to_le_bytes());
        h[56] = 0x42; // disk GUID
        h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
        h[80..84].copy_from_slice(&TEST_NUM_ENTRIES.to_le_bytes());
        h[84..88].copy_from_slice(&TEST_ENTRY_SIZE.to_le_bytes());
        h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let crc = crc32(&h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        h
    };
    let put = |disk: &mut Vec<u8>, lba: u64, bytes: &[u8]| {
        let at = lba as usize * ss;
        disk[at..at + bytes.len()].copy_from_slice(bytes);
    };
    put(&mut disk, 1, &header(1, last_lba, 2));
    put(&mut disk, 2, &entries);
    put(&mut disk, backup_entries, &entries);
    put(&mut disk, last_lba, &header(last_lba, 1, backup_entries));
    disk
}

/// One sector of `disk`.
pub fn sector(disk: &[u8], sector_size: usize, lba: u64) -> &[u8] {
    &disk[lba as usize * sector_size..(lba as usize + 1) * sector_size]
}

/// An ext4 superblock (the 1 KiB at offset 1024) of `blocks` blocks of
/// `block_size` bytes.
pub fn ext4_superblock(block_size: u64, blocks: u64, sixty_four_bit: bool) -> Vec<u8> {
    let mut sb = vec![0u8; 1024];
    let lo = u32::try_from(blocks & 0xFFFF_FFFF).expect("low word");
    sb[4..8].copy_from_slice(&lo.to_le_bytes());
    let log = (block_size / 1024).trailing_zeros();
    sb[24..28].copy_from_slice(&log.to_le_bytes());
    sb[56..58].copy_from_slice(&0xEF53u16.to_le_bytes());
    if sixty_four_bit {
        sb[96..100].copy_from_slice(&0x80u32.to_le_bytes());
        let hi = u32::try_from(blocks >> 32).expect("high word");
        sb[336..340].copy_from_slice(&hi.to_le_bytes());
    }
    sb
}

/// A guest's `/dev` and `/sys/class/block` in a temporary directory, laid
/// out as the kernel and udev lay them out (symlinks included).
pub struct FakeBlock {
    /// Keeps the directory alive.
    pub root: tempfile::TempDir,
    /// The paths `grow` reads.
    pub paths: crate::topology::Paths,
}

impl Default for FakeBlock {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeBlock {
    /// Empty `/dev` and sysfs.
    pub fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dev = root.path().join("dev");
        let class = root.path().join("sys/class/block");
        for d in [
            dev.join("disk/by-label"),
            dev.join("mapper"),
            class.clone(),
            root.path().join("sys/devices/pci0/nvme0"),
            root.path().join("sys/devices/virtual/block"),
        ] {
            fs::create_dir_all(d).expect("dir");
        }
        let paths = crate::topology::Paths {
            dev_dir: dev,
            sys_block: class,
        };
        Self { root, paths }
    }

    fn devices(&self) -> PathBuf {
        self.root.path().join("sys/devices/pci0/nvme0")
    }

    fn link_class(&self, name: &str, target: &std::path::Path) {
        std::os::unix::fs::symlink(target, self.paths.sys_block.join(name)).expect("class link");
        fs::write(self.paths.dev_dir.join(name), "").expect("dev node");
    }

    /// A disk of `bytes` with `sector_size`-byte logical sectors.
    pub fn disk(&self, name: &str, bytes: u64, sector_size: u64) -> &Self {
        let dir = self.devices().join(name);
        fs::create_dir_all(dir.join("queue")).expect("disk");
        fs::write(dir.join("size"), format!("{}\n", bytes / 512)).expect("size");
        fs::write(
            dir.join("queue/logical_block_size"),
            format!("{sector_size}\n"),
        )
        .expect("lbs");
        self.link_class(name, &dir);
        self
    }

    /// Partition `number` of `disk`, of `bytes`.
    pub fn partition(&self, disk: &str, name: &str, number: u32, bytes: u64) -> &Self {
        let dir = self.devices().join(disk).join(name);
        fs::create_dir_all(dir.join("holders")).expect("part");
        fs::write(dir.join("partition"), format!("{number}\n")).expect("partition");
        fs::write(dir.join("size"), format!("{}\n", bytes / 512)).expect("size");
        self.link_class(name, &dir);
        self
    }

    /// A device-mapper device `kernel` named `dm_name` on `partition`.
    pub fn mapping(
        &self,
        partition: &str,
        kernel: &str,
        dm_name: &str,
        uuid: &str,
        bytes: u64,
    ) -> &Self {
        let dir = self
            .root
            .path()
            .join("sys/devices/virtual/block")
            .join(kernel);
        fs::create_dir_all(dir.join("dm")).expect("dm");
        fs::create_dir_all(dir.join("slaves")).expect("slaves");
        fs::write(dir.join("dm/uuid"), format!("{uuid}\n")).expect("uuid");
        fs::write(dir.join("dm/name"), format!("{dm_name}\n")).expect("name");
        fs::write(dir.join("size"), format!("{}\n", bytes / 512)).expect("size");
        fs::write(dir.join("slaves").join(partition), "").expect("slave");
        let holders = fs::canonicalize(self.paths.sys_block.join(partition))
            .expect("partition")
            .join("holders");
        fs::write(holders.join(kernel), "").expect("holder");
        self.link_class(kernel, &dir);
        fs::write(self.paths.dev_dir.join("mapper").join(dm_name), "").expect("mapper");
        self
    }

    /// Point `/dev/disk/by-label/COS_PERSISTENT` at `kernel_name`.
    pub fn label(&self, kernel_name: &str) -> &Self {
        std::os::unix::fs::symlink(
            format!("../../{kernel_name}"),
            self.paths.dev_dir.join("disk/by-label/COS_PERSISTENT"),
        )
        .expect("label");
        self
    }

    /// Set a device's sysfs size.
    pub fn set_size(&self, kernel_name: &str, bytes: u64) {
        let dir = fs::canonicalize(self.paths.sys_block.join(kernel_name)).expect("device");
        fs::write(dir.join("size"), format!("{}\n", bytes / 512)).expect("size");
    }
}

/// A hook a test runs on each [`FakeSystem`] event (to play the kernel's
/// part: a resize changing a sysfs size).
pub type Hook = Rc<RefCell<Option<Box<dyn FnMut(&str)>>>>;

/// Block devices in memory and a record of every program run and ioctl.
#[derive(Default)]
pub struct FakeSystem {
    /// Device contents by path.
    pub devices: std::collections::HashMap<PathBuf, Rc<RefCell<Vec<u8>>>>,
    /// `resize <n> <start> <len>`, `run <program> <args>`, `sync`, in order.
    pub events: Rc<RefCell<Vec<String>>>,
    /// Programs that exit non-zero.
    pub failing: Vec<&'static str>,
    /// Run on every event.
    pub hook: Hook,
}

impl FakeSystem {
    /// Add a device.
    pub fn with_device(mut self, path: PathBuf, data: Vec<u8>) -> Self {
        self.devices.insert(path, Rc::new(RefCell::new(data)));
        self
    }

    /// Run `hook` on every event.
    pub fn on_event(self, hook: impl FnMut(&str) + 'static) -> Self {
        *self.hook.borrow_mut() = Some(Box::new(hook));
        self
    }

    /// The events, without `sync`s.
    pub fn actions(&self) -> Vec<String> {
        self.events
            .borrow()
            .iter()
            .filter(|e| *e != "sync")
            .cloned()
            .collect()
    }

    /// A device's contents.
    pub fn data(&self, path: &std::path::Path) -> Vec<u8> {
        self.devices[path].borrow().clone()
    }
}

fn record(events: &Rc<RefCell<Vec<String>>>, hook: &Hook, event: String) {
    events.borrow_mut().push(event.clone());
    if let Some(h) = hook.borrow_mut().as_mut() {
        h(&event);
    }
}

struct FakeDevice {
    data: Rc<RefCell<Vec<u8>>>,
    writable: bool,
    events: Rc<RefCell<Vec<String>>>,
    hook: Hook,
}

impl crate::system::BlockDevice for FakeDevice {
    fn size_bytes(&mut self) -> io::Result<u64> {
        Ok(self.data.borrow().len() as u64)
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let data = self.data.borrow();
        let at = usize::try_from(offset).expect("offset");
        let src = data
            .get(at..at + buf.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        buf.copy_from_slice(src);
        Ok(())
    }
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        let mut data = self.data.borrow_mut();
        let at = usize::try_from(offset).expect("offset");
        let dst = data
            .get_mut(at..at + buf.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::WriteZero))?;
        dst.copy_from_slice(buf);
        Ok(())
    }
    fn sync(&mut self) -> io::Result<()> {
        record(&self.events, &self.hook, "sync".to_string());
        Ok(())
    }
    fn resize_partition(&mut self, number: u32, start: u64, length: u64) -> io::Result<()> {
        record(
            &self.events,
            &self.hook,
            format!("resize {number} {start} {length}"),
        );
        Ok(())
    }
}

impl crate::system::System for FakeSystem {
    fn open(
        &mut self,
        path: &std::path::Path,
        write: bool,
    ) -> io::Result<Box<dyn crate::system::BlockDevice>> {
        let data = self
            .devices
            .get(path)
            .cloned()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        Ok(Box::new(FakeDevice {
            data,
            writable: write,
            events: self.events.clone(),
            hook: self.hook.clone(),
        }))
    }
    fn run(&mut self, name: &str, args: &[&str]) -> io::Result<bool> {
        record(
            &self.events,
            &self.hook,
            format!("run {name} {}", args.join(" ")),
        );
        Ok(!self.failing.contains(&name))
    }
}

/// Set a device's size in a fake sysfs directly (for a hook).
pub fn set_sysfs_size(sys_block: &std::path::Path, kernel_name: &str, bytes: u64) {
    let dir = fs::canonicalize(sys_block.join(kernel_name)).expect("device");
    fs::write(dir.join("size"), format!("{}\n", bytes / 512)).expect("size");
}

// ---- a ready-made grow scenario ----

/// Logical sector size of a [`Volume`].
pub const VOLUME_SECTOR: usize = 512;
/// Sectors of the pre-laid template a [`Volume`] carries.
pub const TEMPLATE_SECTORS: u64 = 16_384;
/// Sectors of the larger disk the cloud gives the instance.
pub const LARGE_SECTORS: u64 = 32_768;
/// Sectors a test GPT's partition array takes.
const VOLUME_ENTRIES_SECTORS: u64 = 32;
/// First sector of `COS_PERSISTENT`, the last partition.
pub const PERSISTENT_FIRST: u64 = 10_240;
/// `COS_PERSISTENT`'s partition number on a Kairos disk.
pub const PERSISTENT_NUMBER: u32 = 5;
/// A LUKS2 header, scaled down with the disk.
pub const LUKS_HEADER: u64 = 16 * 1024;
/// A sealed partition's mapping `dm/uuid`.
pub const LUKS_UUID: &str = "CRYPT-LUKS2-0123456789abcdef0123456789abcdef-COS_PERSISTENT";
/// The mapping's kernel name.
pub const MAPPING_KERNEL: &str = "dm-0";
/// The mapping's device-mapper name.
pub const MAPPING_NAME: &str = "COS_PERSISTENT";
/// ext4 block size of the test filesystem.
pub const FS_BLOCK: u64 = 1024;

/// Last usable sector of a test GPT on a disk of `disk_sectors`.
#[must_use]
pub fn last_usable(disk_sectors: u64) -> u64 {
    disk_sectors - 1 - VOLUME_ENTRIES_SECTORS - 1
}

/// Bytes of `COS_PERSISTENT` when it ends at a `disk_sectors` disk's last
/// usable sector.
#[must_use]
pub fn persistent_bytes(disk_sectors: u64) -> u64 {
    (last_usable(disk_sectors) - PERSISTENT_FIRST + 1) * VOLUME_SECTOR as u64
}

/// A Kairos-like template (five partitions, `COS_PERSISTENT` last) laid
/// out for [`TEMPLATE_SECTORS`] and copied onto a disk of `disk_sectors`.
#[must_use]
pub fn template_on_disk(disk_sectors: u64) -> Vec<u8> {
    let parts = [
        (2048, 4095),
        (4096, 6143),
        (6144, 8191),
        (8192, 10_239),
        (PERSISTENT_FIRST, last_usable(TEMPLATE_SECTORS)),
    ];
    let mut disk = gpt_disk(VOLUME_SECTOR, TEMPLATE_SECTORS, &parts);
    disk.resize(VOLUME_SECTOR * disk_sectors as usize, 0);
    disk
}

/// A superblock-bearing device whose ext4 filesystem is `fs_bytes`.
#[must_use]
pub fn fs_device(fs_bytes: u64) -> Vec<u8> {
    let mut dev = vec![0u8; 2048];
    dev[1024..2048].copy_from_slice(&ext4_superblock(FS_BLOCK, fs_bytes / FS_BLOCK, false));
    dev
}

/// A guest whose pre-laid template sits on a disk of `disk_sectors`, named
/// as the test likes (`nvme0n1`, `sda`), sealed or not.
pub struct Volume {
    /// The fake `/dev` and sysfs.
    pub block: FakeBlock,
    /// `/dev/<disk>`.
    pub disk: PathBuf,
    /// The device holding the filesystem.
    pub fs: PathBuf,
    /// The partition's kernel name.
    pub partition: String,
    /// Sectors of the disk.
    pub disk_sectors: u64,
    /// The partition is under a LUKS mapping.
    pub sealed: bool,
}

impl Volume {
    /// An unsealed `partition` of `disk`, labelled `COS_PERSISTENT`.
    #[must_use]
    pub fn plain(disk: &str, partition: &str, disk_sectors: u64) -> Self {
        let block = FakeBlock::new();
        block
            .disk(
                disk,
                disk_sectors * VOLUME_SECTOR as u64,
                VOLUME_SECTOR as u64,
            )
            .partition(
                disk,
                partition,
                PERSISTENT_NUMBER,
                persistent_bytes(TEMPLATE_SECTORS),
            )
            .label(partition);
        let disk_path = block.paths.dev_dir.join(disk);
        let fs = block.paths.dev_dir.join(partition);
        Self {
            block,
            disk: disk_path,
            fs,
            partition: partition.to_string(),
            disk_sectors,
            sealed: false,
        }
    }

    /// A sealed `partition` of `disk`: the label names the mapping.
    #[must_use]
    pub fn sealed(disk: &str, partition: &str, disk_sectors: u64) -> Self {
        let block = FakeBlock::new();
        block
            .disk(
                disk,
                disk_sectors * VOLUME_SECTOR as u64,
                VOLUME_SECTOR as u64,
            )
            .partition(
                disk,
                partition,
                PERSISTENT_NUMBER,
                persistent_bytes(TEMPLATE_SECTORS),
            )
            .mapping(
                partition,
                MAPPING_KERNEL,
                MAPPING_NAME,
                LUKS_UUID,
                persistent_bytes(TEMPLATE_SECTORS) - LUKS_HEADER,
            )
            .label(MAPPING_KERNEL);
        let disk_path = block.paths.dev_dir.join(disk);
        let fs = block.paths.dev_dir.join("mapper").join(MAPPING_NAME);
        Self {
            block,
            disk: disk_path,
            fs,
            partition: partition.to_string(),
            disk_sectors,
            sealed: true,
        }
    }

    /// The filesystem's size as the template left it.
    #[must_use]
    pub fn template_fs_bytes(&self) -> u64 {
        let part = persistent_bytes(TEMPLATE_SECTORS);
        if self.sealed {
            return part - LUKS_HEADER;
        }
        part
    }

    /// Plays the kernel: a partition resize changes its sysfs size, and a
    /// `cryptsetup resize` the mapping's.
    pub fn kernel(&self) -> impl FnMut(&str) + 'static {
        let sys_block = self.block.paths.sys_block.clone();
        let partition = self.partition.clone();
        let mapping_bytes = persistent_bytes(self.disk_sectors) - LUKS_HEADER;
        move |event: &str| {
            let words: Vec<&str> = event.split(' ').collect();
            match words.as_slice() {
                ["resize", _, _, len] => {
                    set_sysfs_size(&sys_block, &partition, len.parse().expect("len"));
                }
                ["run", "cryptsetup", "resize", _] => {
                    set_sysfs_size(&sys_block, MAPPING_KERNEL, mapping_bytes);
                }
                _ => {}
            }
        }
    }

    /// The template on the disk, the filesystem as the template left it,
    /// and the kernel played by [`Volume::kernel`]: a first boot.
    #[must_use]
    pub fn first_boot(&self) -> FakeSystem {
        FakeSystem::default()
            .with_device(self.disk.clone(), template_on_disk(self.disk_sectors))
            .with_device(self.fs.clone(), fs_device(self.template_fs_bytes()))
            .on_event(self.kernel())
    }

    /// The event a partition grown to this disk's end records.
    #[must_use]
    pub fn resize_event(&self) -> String {
        format!(
            "resize {PERSISTENT_NUMBER} {} {}",
            PERSISTENT_FIRST * VOLUME_SECTOR as u64,
            persistent_bytes(self.disk_sectors)
        )
    }
}

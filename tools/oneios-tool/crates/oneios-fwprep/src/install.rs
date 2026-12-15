// SPDX-License-Identifier: GPL-3.0-or-later

//! Full firmware installation pipeline (`install.go`): unpacks the System volume and optional OS
//! cryptex (from downloaded members or directly from a local IPSW via stdin/Unix socket), prepares
//! the dyld shared cache, generates the IOKit registry, and prepares the Data volume.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha384};

use crate::cache::{discard_cache_file, host_options, is_cache_file_name, patch_cache, prepare_cache_file};
use crate::data::prepare_data;
use crate::flags::FlagSet;
use crate::image::{
    extract, open_image, open_image_source, AfterWrite, DirEntry, EntryFilter, ExtractOptions, Image, DT_REG,
};
use crate::localfd::receive_firmware_fd;
use crate::localipsw::{open_local_ipsw, IpswMember, LocalIpsw};
use crate::macos::prepare_macos_data;
use crate::registry::install_registry;
use crate::util::{
    errno_text, errorf, hex, mkdir_all, p, path_err, remove, remove_all, symlink, write_file, Error, Result,
};

// The IPSW and the members of it the app downloads, with their sizes unpacked: as in
// FirmwareDownload.java, which changes with them (it has the device tree's packed size).
pub const IPSW_SIZE: u64 = 11_435_790_353;
pub const SYSTEM_IMAGE: &str = "141-10327-223.dmg.aea";
pub const SYSTEM_SIZE: u64 = 8_388_608_000;
pub const CRYPTEX_IMAGE: &str = "141-09773-235.dmg.aea";
pub const CRYPTEX_SIZE: u64 = 2_415_919_104;
pub const DEVICE_TREE: &str = "DeviceTree.d27ap.im4p";
pub const DEVICE_TREE_DIR: &str = "Firmware/all_flash/";
pub const DEVICE_TREE_SIZE: u64 = 51_568;

/// Apple's `BuildManifest.plist` digest of `Firmware/all_flash/DeviceTree.d22ap.im4p` in
/// `iPhone10,3,iPhone10,6_16.5_20F66_Restore.ipsw`: its d22ap "Customer Erase Install (IPSW)"
/// identity (the "Customer Upgrade Install (IPSW)" one records the same). `install` checks the
/// member it staged against it. testdata/20F66-d22ap-devicetree.sha384 keeps the manifest's record
/// and docs/a56.md has the command that re-derives it from the restore file.
pub const D22AP_DEVICE_TREE_SHA384: &str =
    "d1449ee019ffc3cc6aa7e547ed32b7c43e06384b164616c483940788c7a17ca21e1bf4a3ddc164882d7426334b06365f";

pub const PHONE_DEVICE: &str = "iPhone14,7";
pub const PHONE_V54_DEVICE: &str = "iPhone18,2";
pub const MAC_DEVICE: &str = "MacBookAir10,1";

/// A device's firmware: its IPSW and the members of it `install` reads. A watch has no OS
/// cryptex: its shared cache is on the System volume. `cache_on_system` marks the other way a
/// cache stays there: iOS before 17 still loads the System volume's cache beside the cryptex
/// (16.5's is mounted at private/preboot/Cryptexes/OS; only its RSR content is read from it).
/// `cryptex_stored` says the cryptex member can be read in place (AEA members are stored; the
/// 16.5 dmgs are deflate-compressed, so only the download path inflates them).
/// `device_tree_sha384` is the digest Apple's BuildManifest gives the device tree, where the set
/// has one pinned: the ZIP directory has sizes and CRC-32, never a digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareSet {
    pub ipsw_size: u64,
    pub system_image: &'static str,
    pub system_size: u64,
    pub cryptex_image: &'static str,
    pub cryptex_size: u64,
    pub cryptex_stored: bool,
    pub device_tree: &'static str,
    pub device_tree_size: u64,
    pub cache_on_system: bool,
    pub device_tree_sha384: Option<&'static str>,
}

pub fn firmware_for(device: &str) -> Option<FirmwareSet> {
    match device {
        PHONE_DEVICE => Some(FirmwareSet {
            ipsw_size: IPSW_SIZE,
            system_image: SYSTEM_IMAGE,
            system_size: SYSTEM_SIZE,
            cryptex_image: CRYPTEX_IMAGE,
            cryptex_size: CRYPTEX_SIZE,
            device_tree: DEVICE_TREE,
            device_tree_size: DEVICE_TREE_SIZE,
            cache_on_system: false,
            cryptex_stored: true,
            device_tree_sha384: None,
        }),
        // iPhone 17 Pro Max (V54AP): iOS 27.2.1 (24B156), OneiOS's S24 Ultra target.
        PHONE_V54_DEVICE => Some(FirmwareSet {
            ipsw_size: 13_155_803_124,
            system_image: "141-10103-223.dmg.aea",
            system_size: 9_261_023_232,
            cryptex_image: "141-10617-235.dmg.aea",
            cryptex_size: 2_415_919_104,
            device_tree: "DeviceTree.v54ap.im4p",
            device_tree_size: 68_474,
            cache_on_system: false,
            cryptex_stored: true,
            device_tree_sha384: None,
        }),
        "Watch7,1" => Some(FirmwareSet {
            ipsw_size: 5_578_255_034,
            system_image: "141-08453-168.dmg.aea",
            system_size: 5_033_164_800,
            cryptex_image: "",
            cryptex_size: 0,
            device_tree: "DeviceTree.n207sap.im4p",
            device_tree_size: 39_613,
            cryptex_stored: true,
            cache_on_system: false,
            device_tree_sha384: None,
        }),
        // MacBook Air (M1): macOS 27.2.1 (26B131).
        MAC_DEVICE => Some(FirmwareSet {
            ipsw_size: 25_595_954_706,
            system_image: "141-12228-174.dmg.aea",
            system_size: 11_274_289_152,
            cryptex_image: "141-12293-176.dmg.aea",
            cryptex_size: 2_415_919_104,
            device_tree: "DeviceTree.j313ap.im4p",
            device_tree_size: 43_208,
            cryptex_stored: true,
            cache_on_system: false,
            device_tree_sha384: None,
        }),
        // iPad mini (6th generation), Wi-Fi: iPadOS 27.2.1 (24B156), laid out as the phone's.
        "iPad14,1" => Some(FirmwareSet {
            ipsw_size: 11_076_975_641,
            system_image: "141-10472-224.dmg.aea",
            system_size: 8_053_063_680,
            cryptex_image: "141-09336-234.dmg.aea",
            cryptex_size: 2_415_919_104,
            device_tree: "DeviceTree.j310ap.im4p",
            device_tree_size: 40_079,
            cryptex_stored: true,
            cache_on_system: false,
            device_tree_sha384: None,
        }),
        // iPhone X (D22AP, T8015): iOS 16.5 (20F66), OneiOS's Galaxy A56 target
        // (profiles/ios-16.5-a56.toml, docs/a56.md). 16.5's images are plain UDIF dmgs, not
        // .aea, and the SystemOS member is deflate-compressed in the IPSW (its OS member is
        // stored). Pins: the IPSW's ZIP directory, 2026-12-15, for the sizes; the device tree
        // also carries Apple's BuildManifest d22ap digest, which `install` checks the member
        // against (testdata/20F66-d22ap-devicetree.sha384 has the manifest's record).
        "iPhone10,3" => Some(FirmwareSet {
            ipsw_size: 6_165_698_198,
            system_image: "096-04088-077.dmg",
            system_size: 4_728_546_953,
            cryptex_image: "096-04666-078.dmg",
            cryptex_size: 2_726_297_600,
            device_tree: "DeviceTree.d22ap.im4p",
            device_tree_size: 33_694,
            cache_on_system: true,
            cryptex_stored: false,
            device_tree_sha384: Some(D22AP_DEVICE_TREE_SHA384),
        }),
        _ => None,
    }
}

impl FirmwareSet {
    /// The ZIP members `install` reads from the firmware's IPSW, device tree first; the
    /// images are read in place, so they must be stored, not compressed.
    pub fn members<'a>(&self, tree_member_name: &'a str) -> Vec<IpswMember<'a>> {
        let mut out = vec![IpswMember { name: tree_member_name, size: self.device_tree_size, stored: false }];
        if !self.cryptex_image.is_empty() {
            out.push(IpswMember { name: self.cryptex_image, size: self.cryptex_size, stored: self.cryptex_stored });
        }
        out.push(IpswMember { name: self.system_image, size: self.system_size, stored: true });
        out
    }
}

pub(crate) const IOS_CACHE_DIR: &str = "System/Library/Caches/com.apple.dyld";
pub(crate) const MAC_CACHE_DIR: &str = "System/Library/dyld";

/// Only filter the volume that holds the cache. On the phone, writing the symbols
/// just to remove them in `prepare_cache` would cost another 1.25 GB.
pub(crate) fn install_entries(system: bool, cache_dir: &str) -> EntryFilter {
    let cache_dir = cache_dir.to_string();
    Box::new(move |dir: &str, mut entries: Vec<DirEntry>| {
        if system && dir.is_empty() {
            // The APFS driver's placeholder does not belong in the root.
            entries.retain(|e| e.name != ".file");
            return entries;
        }
        if cache_dir.is_empty() || dir != cache_dir {
            return entries;
        }
        entries.retain(|e| !(e.kind == DT_REG && discard_cache_file(&e.name)));
        // The largest subcache sorts last by name. Start it alongside the others.
        if let Some(i) = entries.iter().position(|e| e.name.ends_with(".dyldlinkedit")) {
            entries.swap(0, i);
        }
        entries
    })
}

/// Rebase and rewrite each subcache while its pages are still hot. Waiting for the
/// entire volume to be written can cost a second read of several GB on a phone.
pub(crate) fn install_options(dest: &Path, system: bool, cache_dir: &str) -> ExtractOptions {
    let filter = Some(install_entries(system, cache_dir));
    let after_write = if !cache_dir.is_empty() {
        let prefix_dir = dest.join(cache_dir);
        let host = host_options();
        Some(Box::new(move |path: &Path| -> Result<()> {
            if let Ok(rel) = path.strip_prefix(&prefix_dir) {
                if let Some(name) = rel.to_str() {
                    if !name.contains('/') && is_cache_file_name(name) {
                        return prepare_cache_file(path, host, false);
                    }
                }
            }
            Ok(())
        }) as AfterWrite)
    } else {
        None
    };
    ExtractOptions { filter, after_write }
}

fn format_duration_ms(d: Duration) -> String {
    let ms = (d.as_nanos() + 500_000) / 1_000_000;
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let total_secs = ms / 1_000;
    let rem_ms = ms % 1_000;
    if total_secs < 60 {
        if rem_ms == 0 {
            format!("{total_secs}s")
        } else {
            format!("{total_secs}.{rem_ms:03}s")
        }
    } else {
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        if rem_ms == 0 {
            format!("{mins}m{secs}s")
        } else {
            format!("{mins}m{secs}.{rem_ms:03}s")
        }
    }
}

fn dup_stdin() -> Result<File> {
    // SAFETY: duplicating fd 0 with F_DUPFD_CLOEXEC returns a new owned descriptor or -1 on error.
    let raw = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 0) };
    if raw < 0 {
        return Err(errorf!("dup stdin: {}", errno_text(&io::Error::last_os_error())));
    }
    // SAFETY: `raw` is a fresh open descriptor owned exclusively by us.
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(raw) }))
}

struct RemoveOnDrop(Option<PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// The SHA-384 of a file as lowercase hex: the digest form Apple's `BuildManifest.plist` records.
pub fn file_sha384(path: &Path) -> Result<String> {
    let mut file = File::open(path).map_err(path_err("open", path))?;
    let mut hash = Sha384::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(path_err("read", path))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hex(&hash.finalize()))
}

/// Check a staged device tree against the digest the firmware set pins for it: a truncated or
/// wrong member fails the install here, not later as a root the ikernel cannot boot.
pub fn verify_device_tree(path: &Path, want: &str) -> Result<()> {
    let got = file_sha384(path)?;
    if !got.eq_ignore_ascii_case(want) {
        return Err(errorf!("{}: SHA-384 {got}, not the BuildManifest {want}", p(path)));
    }
    Ok(())
}

/// Make a root ikernel boots out of the downloaded members (or a local IPSW), in `root`.
pub fn install(args: &[String]) -> Result<()> {
    let mut flags = FlagSet::new("install");
    flags.string("firmware", "", "directory of the downloaded members");
    flags.string("root", "", "the root to make");
    flags.string("ikernel", "", "ikernel, which runs the firmware's newfs_apfs for the disk");
    flags.bool("local-ipsw", false, "read a seekable IPSW on stdin or a passed descriptor");
    flags.string("local-ipsw-socket", "", "private Unix socket for IPSW descriptor");
    flags.bool("keep", false, "keep the images afterwards");
    flags.string("device", PHONE_DEVICE, "the device the firmware is for");
    flags.parse(args)?;

    let firmware = flags.get_str("firmware");
    let root_str = flags.get_str("root");
    let ikernel = flags.get_str("ikernel");
    let local = flags.get_bool("local-ipsw");
    let socket = flags.get_str("local-ipsw-socket");
    let keep = flags.get_bool("keep");
    let device = flags.get_str("device");

    if firmware.is_empty() || root_str.is_empty() || ikernel.is_empty() {
        return Err(Error::Usage);
    }
    let Some(fw) = firmware_for(&device) else {
        return Err(errorf!("no firmware known for {device}"));
    };

    let firmware_dir = Path::new(&firmware);
    let root = Path::new(&root_str);
    let img_path = |name: &str| firmware_dir.join(name);

    let mut local_archive: Option<LocalIpsw> = None;
    let mut _local_tree_cleanup = RemoveOnDrop(None);

    if local {
        mkdir_all(firmware_dir, 0o700)?;
        let source = if !socket.is_empty() { receive_firmware_fd(&socket)? } else { dup_stdin()? };
        let tree_member_name = format!("{DEVICE_TREE_DIR}{}", fw.device_tree);
        let members = fw.members(&tree_member_name);
        let archive = open_local_ipsw(source, fw.ipsw_size, &members)?;
        let tree = archive.tree()?;
        // Keep the tiny device tree separate; large AEA members are never copied.
        let local_tree = PathBuf::from(format!("{}.local", img_path(fw.device_tree).display()));
        write_file(&local_tree, &tree, 0o600)?;
        _local_tree_cleanup = RemoveOnDrop(Some(local_tree));
        local_archive = Some(archive);
    }

    let open = |name: &str, plain_fallback: &str| -> Result<Image> {
        let path = img_path(name);
        if let Some(archive) = &local_archive {
            let (reader, size) = archive.section(name)?;
            open_image_source(&path, reader, size)
        } else if path.exists() {
            open_image(&path)
        } else {
            // OneiOS staged image dirs carry decrypted .dmg or os.img / systemos.img directly.
            let stripped = name.strip_suffix(".aea").map(&img_path);
            if let Some(dmg) = stripped.filter(|p| p.exists()) {
                return open_image(&dmg);
            }
            if !plain_fallback.is_empty() {
                let alt = img_path(plain_fallback);
                if alt.exists() {
                    return open_image(&alt);
                }
            }
            open_image(&path)
        }
    };

    remove_all(root)?;

    // CI and the app's fwprep.log both capture stderr. Keep the progress
    // protocol on stdout independent of the timings.
    let mut current = "";
    let mut started = Instant::now();
    let mut step = |name: &'static str| {
        if !current.is_empty() {
            eprintln!("fwprep: {current} took {}", format_duration_ms(started.elapsed()));
        }
        current = name;
        started = Instant::now();
        println!("step {name}");
    };

    // The System volume, with what restore leaves of the Data volume under private/var.
    step("system");
    let system_cache = if fw.cache_on_system || fw.cryptex_image.is_empty() { IOS_CACHE_DIR } else { "" };
    {
        let im = open(fw.system_image, "os.img")?;
        extract(&im, "", root, install_options(root, true, system_cache), Some(&progress_bytes))
            .map_err(|err| err.wrap("system volume"))?;
    }

    // The OS cryptex, where the System volume's System/Cryptexes/OS points, and the shared
    // cache in it; without one the cache is on the System volume.
    let mut cache_dir = root.join(system_cache);
    if !fw.cryptex_image.is_empty() {
        step("cryptex");
        let im = open(fw.cryptex_image, "systemos.img")?;
        let (cryptex_root, cryptex_cache) = if device == MAC_DEVICE {
            (root.join("System/Volumes/Preboot/Cryptexes/OS"), MAC_CACHE_DIR)
        } else {
            (root.join("private/preboot/Cryptexes/OS"), IOS_CACHE_DIR)
        };
        extract(&im, "", &cryptex_root, install_options(&cryptex_root, false, cryptex_cache), Some(&progress_bytes))
            .map_err(|err| err.wrap("OS cryptex"))?;
        drop(im);
        // The cache dyld loads: in the cryptex from iOS 17; on the System volume before it.
        if !fw.cache_on_system {
            cache_dir = cryptex_root.join(cryptex_cache);
        }
        if device == MAC_DEVICE {
            let link_dir = root.join("System/Cryptexes");
            mkdir_all(&link_dir, 0o755)?;
            let link = link_dir.join("OS");
            if fs::symlink_metadata(&link).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
                symlink("../Volumes/Preboot/Cryptexes/OS", &link)?;
            }
        }
    }

    step("cache");
    patch_cache(&cache_dir).map_err(|err| err.wrap("shared cache"))?;

    step("registry");
    let tree_path = if local {
        PathBuf::from(format!("{}.local", img_path(fw.device_tree).display()))
    } else {
        img_path(fw.device_tree)
    };
    if let Some(want) = fw.device_tree_sha384 {
        verify_device_tree(&tree_path, want).map_err(|err| err.wrap("device tree"))?;
    }
    install_registry(root, &tree_path).map_err(|err| err.wrap("registry"))?;

    step("data");
    if device == MAC_DEVICE {
        prepare_macos_data(root).map_err(|err| err.wrap("macOS data volume"))?;
    } else {
        prepare_data(root, &ikernel, false).map_err(|err| err.wrap("data volume"))?;
    }

    // What scripts/demo.sh marks a root it installed with.
    for marker in [".system-volume", "private/var/.data-volume"] {
        write_file(root.join(marker), &[], 0o644)?;
    }
    if !keep && !local {
        for name in [fw.system_image, fw.cryptex_image] {
            if name.is_empty() {
                continue;
            }
            let p = img_path(name);
            let _ = remove(&p);
            let _ = remove(format!("{}.key", p.display()));
        }
    }
    step("done");
    Ok(())
}

pub fn progress_bytes(files: i64, bytes: i64) {
    println!("progress {bytes} {files}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_firmware_table_and_members() {
        let phone = firmware_for(PHONE_DEVICE).unwrap();
        let tree_name = format!("{DEVICE_TREE_DIR}{}", phone.device_tree);
        let members = phone.members(&tree_name);
        assert_eq!(members.len(), 3);
        assert_eq!(members[0].name, "Firmware/all_flash/DeviceTree.d27ap.im4p");
        assert!(!members[0].stored);
        assert_eq!(members[1].name, CRYPTEX_IMAGE);
        assert!(members[1].stored);
        assert_eq!(members[2].name, SYSTEM_IMAGE);
        assert!(members[2].stored);

        let watch = firmware_for("Watch7,1").unwrap();
        let watch_tree = format!("{DEVICE_TREE_DIR}{}", watch.device_tree);
        let watch_members = watch.members(&watch_tree);
        assert_eq!(watch_members.len(), 2);
        assert_eq!(watch_members[0].name, "Firmware/all_flash/DeviceTree.n207sap.im4p");
        assert_eq!(watch_members[1].name, "141-08453-168.dmg.aea");

        let v54 = firmware_for(PHONE_V54_DEVICE).unwrap();
        let v54_tree = format!("{DEVICE_TREE_DIR}{}", v54.device_tree);
        let v54_members = v54.members(&v54_tree);
        assert_eq!(v54_members.len(), 3);
        assert_eq!(v54_members[0].name, "Firmware/all_flash/DeviceTree.v54ap.im4p");
        assert_eq!(v54_members[1].name, "141-10617-235.dmg.aea");
        assert_eq!(v54_members[2].name, "141-10103-223.dmg.aea");

        assert!(firmware_for(MAC_DEVICE).is_some());
        assert!(firmware_for("iPad14,1").is_some());
        assert!(firmware_for("Unknown1,1").is_none());

        // iPhone X (D22AP): iOS 16.5 (20F66), the Galaxy A56 target. Its pins came from the IPSW's
        // ZIP directory (2026-12-15); the device tree also carries Apple's BuildManifest d22ap
        // digest, which `install` checks the staged member against
        // (test_a56_device_tree_pin_is_the_buildmanifest_record). The images are plain dmgs (no
        // AEA); the OS member is stored, the SystemOS member is deflate-compressed. 16.5 still
        // loads the System volume's dyld cache: the cryptex is extracted for its RSR content only.
        let a56 = firmware_for("iPhone10,3").unwrap();
        assert_eq!(a56.ipsw_size, 6_165_698_198);
        assert_eq!(a56.system_image, "096-04088-077.dmg");
        assert_eq!(a56.system_size, 4_728_546_953);
        assert_eq!(a56.cryptex_image, "096-04666-078.dmg");
        assert_eq!(a56.cryptex_size, 2_726_297_600);
        assert_eq!(a56.device_tree, "DeviceTree.d22ap.im4p");
        assert_eq!(a56.device_tree_size, 33_694);
        assert!(a56.cache_on_system);
        let a56_tree = format!("{DEVICE_TREE_DIR}{}", a56.device_tree);
        let a56_members = a56.members(&a56_tree);
        assert_eq!(a56_members.len(), 3);
        assert_eq!(a56_members[0].name, "Firmware/all_flash/DeviceTree.d22ap.im4p");
        assert!(!a56_members[0].stored);
        assert_eq!(a56_members[1].name, "096-04666-078.dmg");
        assert!(!a56_members[1].stored);
        assert_eq!(a56_members[2].name, "096-04088-077.dmg");
        assert!(a56_members[2].stored);
    }

    #[test]
    fn test_install_usage_and_unknown_device() {
        assert!(matches!(install(&[]), Err(Error::Usage)));
        let err = install(&[
            "-firmware".into(),
            "/tmp/fw".into(),
            "-root".into(),
            "/tmp/root".into(),
            "-ikernel".into(),
            "/tmp/ikernel".into(),
            "-device".into(),
            "NoSuch1,1".into(),
        ])
        .unwrap_err();
        assert_eq!(err.to_string(), "no firmware known for NoSuch1,1");
    }

    /// Apple's record of the 20F66 d22ap device tree, copied from the restore file's
    /// BuildManifest.plist (docs/a56.md re-derives it from that file).
    const D22AP_MANIFEST: &str = include_str!("../testdata/20F66-d22ap-devicetree.sha384");

    /// (member path, unpacked size, SHA-384) from the checked-in BuildManifest record.
    fn d22ap_manifest_record() -> (&'static str, u64, &'static str) {
        let line =
            D22AP_MANIFEST.lines().find(|line| !line.trim_start().starts_with('#') && !line.trim().is_empty()).unwrap();
        let mut cols = line.split_whitespace();
        let path = cols.next().unwrap();
        let size = cols.next().unwrap().parse::<u64>().unwrap();
        let digest = cols.next().unwrap();
        assert!(cols.next().is_none(), "one record per line: {line}");
        (path, size, digest)
    }

    #[test]
    fn test_a56_device_tree_pin_is_the_buildmanifest_record() {
        let (record_path, record_size, record_digest) = d22ap_manifest_record();
        let a56 = firmware_for("iPhone10,3").unwrap();
        assert_eq!(a56.device_tree_sha384, Some(record_digest));
        assert_eq!(a56.device_tree_size, record_size);
        assert_eq!(format!("{DEVICE_TREE_DIR}{}", a56.device_tree), record_path);
        // The sets whose members are pinned by the IPSW's ZIP directory alone carry no digest.
        assert_eq!(firmware_for(PHONE_DEVICE).unwrap().device_tree_sha384, None);
        assert_eq!(firmware_for(PHONE_V54_DEVICE).unwrap().device_tree_sha384, None);
    }

    #[test]
    fn test_file_sha384_is_sha_384() {
        // NIST's SHA-384 of "abc": the hasher must be SHA-384, not SHA-256 or a CRC.
        let dir = crate::util::testutil::TempDir::new();
        let file = dir.join("abc");
        write_file(&file, b"abc", 0o600).unwrap();
        assert_eq!(
            file_sha384(&file).unwrap(),
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        );
    }

    #[test]
    fn test_device_tree_check_rejects_a_mismatched_member() {
        let dir = crate::util::testutil::TempDir::new();
        let tree = dir.join("DeviceTree.d22ap.im4p");
        write_file(&tree, b"not the d22ap device tree", 0o600).unwrap();
        let (_, _, want) = d22ap_manifest_record();
        let err = verify_device_tree(&tree, want).unwrap_err().to_string();
        assert!(err.contains("SHA-384") && err.contains(want), "{err}");
        // The same bytes pass against their own digest, so it is the comparison rejecting them.
        let own = file_sha384(&tree).unwrap();
        assert_eq!(own.len(), 96);
        verify_device_tree(&tree, &own).unwrap();
        // A truncated member (a cut-off download) fails the same way.
        write_file(&tree, &vec![0u8; 100], 0o600).unwrap();
        assert!(verify_device_tree(&tree, &own).is_err());
    }
}

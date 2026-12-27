//! Whether a path is on another computer: SMB/CIFS, NFS and the like. Every open and
//! stat on a network share costs a round trip, so previews, tag reading and folder
//! watching treat such paths more carefully than a local disk.
//!
//! Each system answers in its own way: Linux reads its mount table
//! (`/proc/self/mounts`), macOS asks `statfs` whether the filesystem is local, and
//! Windows knows by the path (a UNC name) or the drive type. The parsing helpers are
//! pure, so the table formats can be tested on any system.

use std::path::Path;

/// Filesystems whose contents live on another computer, as mount tables name them.
const NETWORK: &[&str] = &[
    "9p", "afp", "afpfs", "ceph", "cifs", "davfs", "davfs2", "fuse.ceph", "fuse.davfs", "fuse.davfs2",
    "fuse.glusterfs", "fuse.nfs", "fuse.rclone", "fuse.sshfs", "fuse.smbnetfs", "glusterfs", "ncpfs",
    "nfs", "nfs4", "rclone", "smb3", "smbfs", "smbnetfs", "sshfs", "webdav", "webdavs",
];

/// Whether a filesystem type names a network filesystem (SMB, NFS, SSHFS, WebDAV…).
pub fn is_network_filesystem(fstype: &str) -> bool {
    NETWORK.contains(&fstype) || fstype.starts_with("nfs") || fstype.starts_with("cifs")
}

/// Whether Linux's mount table (`/proc/self/mounts`) puts `path` under a network mount.
/// Each line is `device mountpoint fstype options …`; the longest mountpoint that is a
/// prefix of the path decides (so a local disk mounted inside a network folder is local).
/// Octal escapes in mountpoints (`\040` for a space) are decoded the way the kernel writes them.
pub fn mount_table_says(table: &str, path: &Path) -> bool {
    let mut best: Option<(usize, &str)> = None;
    for line in table.lines() {
        let mut fields = line.split_whitespace();
        let (Some(_device), Some(mountpoint), Some(fstype)) = (fields.next(), fields.next(), fields.next()) else { continue };
        // A mount line has at least options too; anything shorter is not a real row.
        if fields.next().is_none() { continue }
        let mount = std::path::PathBuf::from(unescape(mountpoint));
        if path.starts_with(&mount) {
            let length = mount.as_os_str().len();
            if best.is_none_or(|(longest, _)| length >= longest) { best = Some((length, fstype)) }
        }
    }
    best.is_some_and(|(_, fstype)| is_network_filesystem(fstype))
}

/// The mount table writes a space (or a backslash) in a name as octal, such as `\040`.
fn unescape(name: &str) -> String {
    let (mut out, mut rest) = (vec![], name.as_bytes());
    while let Some((&byte, after)) = rest.split_first() {
        let code = after.get(..3).filter(|_| byte == b'\\').and_then(|digits| u8::from_str_radix(std::str::from_utf8(digits).ok()?, 8).ok());
        out.push(code.unwrap_or(byte));
        rest = if code.is_some() { &after[3..] } else { after };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether a path is a Windows UNC name (`\\server\share\…`, or `//server/share/…`).
/// Pure text, so it can be tested on any system.
#[cfg(any(test, windows))]
pub fn unc_path(path: &Path) -> bool {
    let name = path.as_os_str().to_string_lossy();
    let rest = name.strip_prefix(r"\\").or_else(|| name.strip_prefix("//"));
    rest.is_some_and(|rest| !rest.is_empty())
}

/// Whether `path` is on a network share: SMB/CIFS, NFS, SSHFS, WebDAV and the like.
pub fn is_remote(path: &Path) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = path;
        false
    }
    #[cfg(windows)]
    {
        if unc_path(path) { return true }
        // A drive letter: ask Windows whether it is a network drive (DRIVE_REMOTE = 4).
        if let Some(std::path::Component::Prefix(prefix)) = path.components().next() {
            if let std::path::Prefix::Disk(letter) | std::path::Prefix::VerbatimDisk(letter) = prefix.kind() {
                return windows_drive_is_remote(letter);
            }
        }
        false
    }
    #[cfg(target_os = "macos")]
    {
        macos_is_remote(path)
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_arch = "wasm32")))]
    {
        let table = crate::files::read(Path::new("/proc/self/mounts"), 1 << 20).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default();
        mount_table_says(&table, path)
    }
    #[cfg(not(any(unix, windows, target_arch = "wasm32")))]
    {
        let _ = path;
        false
    }
}

#[cfg(windows)]
fn windows_drive_is_remote(letter: u8) -> bool {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    let root = HSTRING::from(format!("{}:\\", letter as char));
    // SAFETY: a live, zero-ended string; 4 is DRIVE_REMOTE in Windows' drive types.
    unsafe { GetDriveTypeW(&root) == 4 }
}

/// On macOS a filesystem is local when `statfs` says `MNT_LOCAL`; anything else is another computer's.
#[cfg(target_os = "macos")]
fn macos_is_remote(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: an all-zero statfs is valid to fill in; the call writes only into it.
    let mut info: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `name` is a live C string and `info` is ours to write to.
    if unsafe { libc::statfs(name.as_ptr(), &mut info) } != 0 { return false }
    (info.f_flags as u64 & libc::MNT_LOCAL as u64) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
/dev/sda1 / ext4 rw,relatime 0 0
proc /proc proc rw 0 0
nas:/export/photos /mnt/nas nfs rw 0 0
//server/share /mnt/share cifs rw 0 0
/dev/sdb1 /mnt/nas/local ext4 rw 0 0
sshfs#me@host:/home /home/me/remote fuse.sshfs rw 0 0
server:/data /mnt/My\\040Share nfs4 rw 0 0
//server/pub /mnt/backup smb3 rw 0 0
odd line
";

    #[test]
    fn network_filesystems_are_known_by_name() {
        for yes in ["nfs", "nfs4", "cifs", "smb3", "afp", "sshfs", "fuse.sshfs", "9p", "davfs2", "fuse.rclone", "glusterfs", "ceph", "webdav"] {
            assert!(is_network_filesystem(yes), "{yes}");
        }
        for no in ["ext4", "btrfs", "xfs", "vfat", "exfat", "apfs", "tmpfs", "overlay", "proc", "fuse.gvfsd-fuse", ""] {
            assert!(!is_network_filesystem(no), "{no}");
        }
    }

    #[test]
    fn the_mount_table_decides_by_the_longest_matching_mount() {
        let remote = |p: &str| mount_table_says(SAMPLE, Path::new(p));
        assert!(remote("/mnt/nas/photos/a.jpg"));
        assert!(remote("/mnt/nas"));
        assert!(remote("/mnt/share/x"));
        assert!(remote("/home/me/remote/dir/b.png"));
        assert!(remote("/mnt/My Share/c.jpg"), "a space written as \\040 in the table");
        assert!(remote("/mnt/backup/z.jpg"));
        // A local disk mounted inside a network folder is local; a name that only starts like a mount is not under it.
        assert!(!remote("/mnt/nas/local/photo.jpg"));
        assert!(!remote("/mnt/nas2/photo.jpg"));
        assert!(!remote("/mnt/share2"));
        assert!(!remote("/home/photo.jpg"));
        assert!(!remote("/"));
        // No table, or only noise, means nothing is known to be remote.
        assert!(!mount_table_says("", Path::new("/mnt/nas/a.jpg")));
        assert!(!mount_table_says("odd\n\n", Path::new("/mnt/nas/a.jpg")));
    }

    #[test]
    fn windows_unc_names_are_remote_and_drive_paths_are_not_unc() {
        assert!(unc_path(Path::new(r"\\server\share\folder\photo.jpg")));
        assert!(unc_path(Path::new("//server/share/folder/photo.jpg")));
        assert!(!unc_path(Path::new(r"C:\Users\me\photo.jpg")));
        assert!(!unc_path(Path::new("/mnt/nas/photo.jpg")));
        assert!(!unc_path(Path::new("relative/photo.jpg")));
        assert!(!unc_path(Path::new("\\\\")) && !unc_path(Path::new("//")));
    }

    #[test]
    fn a_local_temporary_folder_is_not_remote() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_remote(dir.path()), "a temp folder should be on this computer");
        assert!(!is_remote(&dir.path().join("photo.jpg")));
    }
}

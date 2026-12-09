use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::Context as _;
use ext4_lwext4::{mkfs, OpenFlags};

use crate::{
    build::TwizzlerCompilation, third_party::DiskFile, triple::Triple, DiskCmd, DiskImageOptions,
};

const DISK_IMAGE_SIZE: u64 = 1024 * 1024 * 1024 * 100; // 100 GB

/// Stamp `mtime` on the image entry `dest`. `ext4-lwext4` wraps no setter and keeps its mount
/// point private, so this calls lwext4 directly. The crate names mounts `/mp<n>/` from a
/// process-wide counter, and xtask has one image mounted at a time, so the mount point that does
/// not answer ENOENT is the live one.
fn set_image_mtime(dest: &str, mtime: SystemTime) -> anyhow::Result<()> {
    const ENOENT: i32 = 2;
    let secs = mtime
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .min(u32::MAX as u64) as u32;
    let rel = dest.trim_start_matches('/');
    for n in 0..64 {
        let path = CString::new(format!("/mp{n}/{rel}"))?;
        match unsafe { ext4_lwext4_sys::ext4_mtime_set(path.as_ptr(), secs) } {
            0 => return Ok(()),
            ENOENT => continue,
            e => anyhow::bail!("setting mtime of {} in the disk image: errno {}", dest, e),
        }
    }
    anyhow::bail!("no mounted lwext4 mount point holds {}", dest)
}

/// Create directory `path` if absent, tolerating an existing one, and give a directory that has
/// no mtime yet the current time as its creation time. lwext4 zeroes the time at creation and
/// never updates it afterwards (its parent-time updates are compiled out), so a directory only
/// ever has what is put on it here; one that already has a time keeps it across rebuilds.
fn make_dir(ext4: &ext4_lwext4::Ext4Fs, path: &str) -> anyhow::Result<()> {
    if !ext4.exists(path) {
        ext4.mkdir(path, 0o755)
            .with_context(|| format!("creating directory {} in the disk image", path))?;
    }
    if ext4.metadata(path)?.mtime == 0 {
        set_image_mtime(path, SystemTime::now())?;
    }
    Ok(())
}

/// Copy host file `src` to `dest` in the image, replacing any existing entry, and carry its mtime
/// across: lwext4 zeroes every timestamp on a fresh inode and never touches them again, so
/// without this every shipped file stats as 1970 on the target.
fn install_file(ext4: &ext4_lwext4::Ext4Fs, src: &Path, dest: &str) -> anyhow::Result<()> {
    if ext4.exists(dest) {
        ext4.remove(dest)?;
    }
    let mut dest_file = ext4
        .open(dest, OpenFlags::READ | OpenFlags::WRITE | OpenFlags::CREATE)
        .with_context(|| format!("creating {} in the disk image", dest))?;
    let mut src_file = File::open(src).with_context(|| format!("reading {}", src.display()))?;
    std::io::copy(&mut src_file, &mut dest_file)?;
    dest_file.flush()?;
    drop(dest_file);
    set_image_mtime(dest, src_file.metadata()?.modified()?)
}

/// [`install_file`], unless the image already has `dest` with the size and mtime of `src`. For
/// data that is large and rarely changes; a file rewritten in place by the guest keeps its mtime
/// (lwext4 never updates one) and would not be restored by this.
fn install_file_if_changed(ext4: &ext4_lwext4::Ext4Fs, src: &Path, dest: &str) -> anyhow::Result<()> {
    let meta = src.metadata()?;
    let secs = meta
        .modified()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if ext4.exists(dest) {
        let have = ext4.metadata(dest)?;
        if have.size == meta.len() && have.mtime == secs {
            return Ok(());
        }
    }
    install_file(ext4, src, dest)
}

/// Every file under `dir`, with its path relative to `dir`, in name order.
fn walk_files(dir: &Path, rel: &Path, out: &mut Vec<(PathBuf, PathBuf)>) -> anyhow::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let rel = rel.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            walk_files(&entry.path(), &rel, out)?;
        } else {
            out.push((entry.path(), rel));
        }
    }
    Ok(())
}

/// Where `copy_twizzler_build` stages the `#[test]` binaries. The guest reaches these as
/// `/pkg/twizzler/test`, via the `/pkg -> /ext/sysroot/pkg` symlink `init` sets up; keep this in
/// step with the first entry of `unittest`'s `SEARCH_DIRS`.
const TEST_DIR_ON_DISK: &str = "/sysroot/pkg/twizzler/test";

/// Where the ext4 data disk lives: the caller's `--disk-image`, or the shared default.
///
/// The default is shared by every invocation for a triple, including across profiles, which is why
/// writing it is serialized (see [`crate::imagelock`]). A caller that wants to build without
/// touching the build tree's copy passes its own path; it is created if absent and updated in
/// place if present.
pub fn image_path(triple: &Triple, over: Option<&Path>) -> PathBuf {
    over.map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from(format!("target/disk-{}.img", triple)))
}

pub fn create_fresh_disk_image(triple: &Triple, path: &Path) -> anyhow::Result<()> {
    println!("Creating disk image for {} at {}", triple, path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if let Ok(f) = OpenOptions::new().write(true).create(true).open(&path) {
        f.set_len(DISK_IMAGE_SIZE).unwrap();
    }

    let device = ext4_lwext4::FileBlockDevice::open(path)?;
    let options = mkfs::MkfsOptions {
        ..Default::default()
    };
    mkfs(device, &options).unwrap();

    copy_sysroot(triple, path, true)?;

    Ok(())
}

pub fn copy_sysroot(triple: &Triple, path: &Path, force: bool) -> anyhow::Result<()> {
    let sysroot = crate::toolchain::get_sysroots_root()?.join(triple.to_string());

    let mut latest_time = std::time::UNIX_EPOCH;
    let mut total_bytes = 0;
    let mut total_files = 0;
    walkdir::WalkDir::new(&sysroot)
        .into_iter()
        .for_each(|entry| {
            let entry = entry.unwrap();
            total_files += 1;
            total_bytes += entry.metadata().unwrap().len();

            if entry.file_type().is_file() {
                if let Ok(metadata) = entry.metadata() {
                    if let Ok(modified) = metadata.modified() {
                        if modified > latest_time {
                            latest_time = modified;
                        }
                    }
                }
            }
        });

    if std::fs::exists(&path)? {
        let image_time = std::fs::metadata(&path)?.modified()?;

        if image_time > latest_time && !force {
            println!("Disk image sysroot is up to date, skipping sysroot copy.");
            return Ok(());
        }
    } else {
        return create_fresh_disk_image(triple, path);
    }

    println!("Copying sysroot to disk image for {}", triple,);

    let device = ext4_lwext4::FileBlockDevice::open(path)?;
    let ext4 = ext4_lwext4::Ext4Fs::mount(device, false)?;
    make_dir(&ext4, "/")?;

    let mut completed_files = 0;
    let mut completed_bytes = 0;

    make_dir(&ext4, "/sysroot")?;

    walkdir::WalkDir::new(&sysroot)
        .into_iter()
        .try_for_each(|entry| {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();

            print!(
                "copying {:5}/{:5} MB ({:10}/{:10} files): {}                           \r",
                completed_bytes / (1024 * 1024),
                total_bytes / (1024 * 1024),
                completed_files,
                total_files,
                entry.file_name().display(),
            );
            std::io::stdout().flush().unwrap();

            let image_path = entry.path().strip_prefix(&sysroot).unwrap();
            if entry.file_type().is_file() {
                let mut dest = Path::new("/sysroot").to_path_buf();
                for comp in image_path.parent().unwrap().components() {
                    dest.push(comp);

                    make_dir(&ext4, dest.to_str().unwrap())?;
                }
                dest.push(image_path.file_name().unwrap());

                install_file(&ext4, entry.path(), dest.to_str().unwrap())?;
            } else if entry.file_type().is_dir() {
                let mut dest = Path::new("/sysroot").to_path_buf();
                for comp in image_path.components() {
                    dest.push(comp);
                    make_dir(&ext4, dest.to_str().unwrap())?;
                }
                set_image_mtime(dest.to_str().unwrap(), metadata.modified()?)?;
            } else if entry.file_type().is_symlink() {
                let target = std::fs::read_link(entry.path()).unwrap();
                let mut link = Path::new("/sysroot").to_path_buf();
                link.push(image_path);
                if ext4.exists(link.to_str().unwrap()) {
                    ext4.remove(link.to_str().unwrap()).unwrap();
                }
                ext4.symlink(target.to_str().unwrap(), link.to_str().unwrap())
                    .unwrap();
            }

            completed_bytes += metadata.len();
            completed_files += 1;

            Ok::<_, anyhow::Error>(())
        })?;

    // Both are provided by the initrd at *runtime*, so the copies staged into the sysroot at
    // toolchain-install time are never loaded and can be arbitrarily old. Dropping them here keeps
    // a stale build from being what an on-target link resolves against; `copy_twizzler_build`
    // puts the freshly built libtwz_rt.so back, which is the only copy that should ever be linked.
    ext4.remove("/sysroot/lib/libtwz_rt.so").unwrap();
    ext4.remove("/sysroot/lib/libc.so").unwrap();
    make_dir(&ext4, "/sysroot/pkg")?;
    make_dir(&ext4, "/sysroot/etc")?;

    install_file(&ext4, Path::new("/etc/services"), "/sysroot/etc/services")?;

    let _ = ext4.remove("/sysroot/etc/resolv.conf");
    let mut file = ext4
        .open(
            "/sysroot/etc/resolv.conf",
            OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE | OpenFlags::READ,
        )
        .unwrap();
    write!(file, "nameserver 8.8.8.8\n").unwrap();
    file.flush().unwrap();
    drop(file);
    // Generated here, so the build is the only time it has.
    set_image_mtime("/sysroot/etc/resolv.conf", SystemTime::now())?;

    ext4.symlink("/pkg/ncurses/share/terminfo", "/sysroot/etc/terminfo")
        .unwrap();

    Ok(())
}

/// The names `uuhelper` answers to, read from its own manifest rather than duplicated here.
///
/// uuhelper is a multi-call binary: it picks the utility from the file stem of `argv[0]`, so each
/// name is a symlink to the one executable. The set is exactly the `feat_os_twizzler` feature
/// list, because that is what decides which `uu_*` crates are compiled in -- a name not in it
/// resolves to a binary that then fails to dispatch, which is a worse failure than the name
/// simply not existing.
///
/// Derived, not copied: a hardcoded list here drifted within minutes of being written, when
/// uuhelper gained 15 utilities in another session. Reading the manifest makes that class of
/// skew impossible rather than merely discouraged.
fn uuhelper_utils(repo_root: &Path) -> anyhow::Result<Vec<String>> {
    let manifest_path = repo_root.join("src/bin/uuhelper/Cargo.toml");
    let manifest = cargo_toml::Manifest::from_path(&manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let feats = manifest
        .features
        .get("feat_os_twizzler")
        .ok_or_else(|| anyhow::anyhow!("uuhelper has no feat_os_twizzler feature"))?;
    Ok(feats.clone())
}

/// Files staged verbatim onto the data disk, from `[workspace.metadata] disk-files` in the root
/// manifest: `{ from = <repo-relative path>, to = <path in the image> }`, plus those declared by
/// third-party bundles.
///
/// The initrd cannot carry these -- its entries name built artifacts (`crate:`/`lib:`/
/// `third-party:`), and it is read whole at boot whether or not anything opens them. The disk is
/// demand-paged, so a file here costs nothing until something reads it.
///
/// `to` is the path *in the image*, matching the rest of this module rather than what the guest
/// sees; init symlinks `/pkg` to `/ext/sysroot/pkg`, so `/sysroot/pkg/twizzler/scripts/x` is
/// `/pkg/twizzler/scripts/x` on Twizzler.
///
/// Entries name one file each rather than globbing a directory. A glob that silently matches
/// nothing is how a file stops shipping without anyone noticing, so a missing source is an error
/// here instead, unless the entry says `optional = true` (files not every checkout has).
fn disk_files(
    build: &TwizzlerCompilation,
    config: &crate::BuildConfig,
    repo_root: &Path,
) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let workspace = build.borrow_user_workspace();
    let mut entries = Vec::new();
    if let Some(list) = workspace
        .custom_metadata()
        .and_then(|m| m.get("disk-files"))
    {
        let list = list
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("disk-files must be an array"))?;
        for item in list {
            entries.push(DiskFile::parse(item, Path::new(""))?);
        }
    }
    let third_party = crate::third_party::third_party(workspace)?;
    let mut out = Vec::new();
    for file in entries.iter().chain(&third_party.disk_files) {
        let DiskFile {
            from, to, optional, ..
        } = file;
        let src = match &file.build {
            Some(name) => {
                let Some(ext) = third_party.builds.iter().find(|b| b.name == *name) else {
                    anyhow::bail!("disk-files entry names unknown build {}", name);
                };
                // Already noted when the build itself was skipped.
                if ext.missing().is_some() {
                    continue;
                }
                repo_root.join(ext.out_dir(config)).join(from)
            }
            None => repo_root.join(from),
        };
        if *optional && !src.exists() {
            eprintln!(
                "note: skipping optional disk file {} (not present)",
                src.display()
            );
            continue;
        }
        if file.dir {
            let mut files = Vec::new();
            walk_files(&src, Path::new(""), &mut files)
                .with_context(|| format!("disk-files directory `{}`", src.display()))?;
            // An empty directory is a file list that silently matched nothing.
            if files.is_empty() {
                anyhow::bail!("disk-files directory `{}` is empty", src.display());
            }
            for (path, rel) in files {
                out.push((path, format!("{}/{}", to.trim_end_matches('/'), rel.display())));
            }
            continue;
        }
        if !src.is_file() {
            anyhow::bail!("disk-files entry `{}` is not a file", src.display());
        }
        out.push((src, to.to_string()));
    }
    Ok(out)
}

pub fn copy_twizzler_build(
    build: &TwizzlerCompilation,
    config: &crate::BuildConfig,
    path: &Path,
) -> anyhow::Result<()> {
    let triple = &config.twz_triple();
    copy_sysroot(triple, path, false)?;
    let device = ext4_lwext4::FileBlockDevice::open(path)?;
    let ext4 = ext4_lwext4::Ext4Fs::mount(device, false)?;

    println!("Copying Twizzler build to disk image for {}", triple,);
    // mkfs leaves these two at zero as well; `copy_sysroot` may have returned before its mount.
    make_dir(&ext4, "/")?;
    make_dir(&ext4, "/lost+found")?;
    for cd in build
        .borrow_user_compilation()
        .as_ref()
        .unwrap()
        .cdylibs
        .iter()
        .chain(
            build
                .borrow_user_compilation()
                .as_ref()
                .unwrap()
                .binaries
                .iter(),
        )
    {
        make_dir(&ext4, "/sysroot")?;
        make_dir(&ext4, "/sysroot/pkg")?;
        make_dir(&ext4, "/sysroot/pkg/twizzler")?;
        make_dir(&ext4, "/sysroot/pkg/twizzler/bin")?;
        make_dir(&ext4, "/sysroot/pkg/twizzler/lib")?;
        let mut dest = Path::new("/sysroot/pkg/twizzler").to_path_buf();

        if cd.path.extension().is_some_and(|x| x == "so") {
            dest.push("lib");
        } else {
            dest.push("bin");
        }

        dest.push(cd.path.file_name().unwrap());

        install_file(&ext4, &cd.path, dest.to_str().unwrap())?;

        // Also install the runtime under its conventional name, so an on-target
        // `rustc`/`ld.lld` resolves -ltwz_rt from -L/sysroot/lib like any other library. Every
        // other `twz_rt_*` provider a Twizzler binary needs is already there; without this the
        // link fails with ~20 undefined symbols and no hint that the library exists at all.
        // Copied from the build output rather than left as the sysroot's staged copy: that one
        // is written at toolchain-install time and goes stale as soon as the runtime is rebuilt.
        if cd.path.file_name().is_some_and(|n| n == "libtwz_rt.so") {
            install_file(&ext4, &cd.path, "/sysroot/lib/libtwz_rt.so")?;
        }
    }

    // libc.so gets the same treatment as libtwz_rt.so above, for the same reason: `copy_sysroot`
    // deletes the staged copy (a stale one is a link-time trap -- an on-target `-lc` against an
    // old libc.so mismatches the initrd's runtime copy), so something must put a current one
    // back. Without it, lld silently satisfies `-lc` from libc.a, and a statically-linked mlibc
    // never receives its entry stack -- every such binary runs with libc state (environ
    // included) that nothing initialized. Freshness source is the toolchain sysroot, which is
    // also where the initrd's runtime copy comes from.
    let libc_src = crate::toolchain::get_sysroots_root()?
        .join(triple.to_string())
        .join("lib/libc.so");
    install_file(&ext4, &libc_src, "/sysroot/lib/libc.so")?;

    // uuhelper's aliases are made here, at image build time, rather than by init on every boot.
    // They describe the contents of the image, so they belong to whatever writes the image: as
    // runtime work they cost a naming call per utility per boot and, being naming-server nodes
    // rather than ext4 entries, they did not survive into the image at all -- every boot rebuilt
    // state that was already known when the disk was made.
    //
    // Guarded on uuhelper actually being staged: a link to a binary that is not there resolves
    // to a name that then fails to spawn, which is a worse failure than the name not existing.
    if ext4.exists("/sysroot/pkg/twizzler/bin/uuhelper") {
        for util in uuhelper_utils(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .as_path(),
        )? {
            let link = format!("/sysroot/pkg/twizzler/bin/{}", util);
            if ext4.exists(&link) {
                ext4.remove(&link).unwrap();
            }
            // The target is a *guest* path, not an image path: it is resolved on Twizzler, where
            // the image's /sysroot is reached as /pkg. Same convention as the terminfo link above.
            ext4.symlink("/pkg/twizzler/bin/uuhelper", &link).unwrap();
        }
    }

    // The `#[test]` binaries go on the disk rather than into the initrd. The initrd is read whole
    // through UEFI block I/O at boot (~90MB/s) whether or not a test ever runs; the disk is
    // demand-paged, so only the binaries actually spawned cost anything. Their own directory keeps
    // them out of PATH and out of the way of the real programs in bin/.
    if let Some(test_comp) = build.borrow_user_test_compilation().as_ref() {
        for dir in [
            "/sysroot",
            "/sysroot/pkg",
            "/sysroot/pkg/twizzler",
            TEST_DIR_ON_DISK,
        ] {
            make_dir(&ext4, dir)?;
        }
        for test in test_comp.tests.iter() {
            let dest = Path::new(TEST_DIR_ON_DISK).join(test.path.file_name().unwrap());
            install_file(&ext4, &test.path, dest.to_str().unwrap())?;
        }
    }

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for (src, dest) in disk_files(build, config, &repo_root)? {
        // lwext4 has no recursive mkdir, and `to` may name a directory nothing else creates.
        // Existing directories are not an error here (the staging above relies on the same).
        if let Some(parent) = Path::new(&dest).parent().and_then(|p| p.to_str()) {
            let mut acc = String::new();
            for part in parent.split('/').filter(|p| !p.is_empty()) {
                acc.push('/');
                acc.push_str(part);
                let _ = make_dir(&ext4, &acc);
            }
        }
        install_file_if_changed(&ext4, &src, &dest)?;
    }

    Ok(())
}

pub fn do_disk_image(opts: DiskImageOptions) -> anyhow::Result<()> {
    let triple = opts.config.twz_triple();
    let path = image_path(&triple, opts.disk_image.as_deref());
    let _image_lock = crate::imagelock::image_lock(&path)?;
    match opts.cmd {
        DiskCmd::Reset => create_fresh_disk_image(&triple, &path),
        DiskCmd::Setup => copy_sysroot(&triple, &path, opts.force),
    }
}

/// Where `e2fsck` lives. It is an `sbin` program, so a normal user's PATH usually does not have
/// it; try the usual locations before concluding it is not installed.
const E2FSCK_CANDIDATES: [&str; 3] = ["e2fsck", "/usr/sbin/e2fsck", "/sbin/e2fsck"];

/// What the host's `e2fsck` said about an ext4 image.
#[derive(Debug)]
pub struct FsckReport {
    /// e2fsck's exit status, or `None` if a signal killed it.
    pub code: Option<i32>,
    /// stdout and stderr together: this is where e2fsck describes what it found.
    pub output: String,
}

impl FsckReport {
    /// e2fsck's exit status is a bitmask, and zero is the only value meaning "nothing to report".
    pub fn clean(&self) -> bool {
        self.code == Some(0)
    }

    /// One line naming what the exit status means, since the bits are not self-describing.
    pub fn describe(&self) -> String {
        let Some(code) = self.code else {
            return "e2fsck was killed by a signal".to_string();
        };
        if code == 0 {
            return "no errors".to_string();
        }
        let mut bits = Vec::new();
        for (bit, what) in [
            (1, "errors corrected"),
            (2, "errors corrected, reboot advised"),
            (4, "errors left uncorrected"),
            (8, "operational error"),
            (16, "usage error"),
            (32, "cancelled"),
            (128, "shared library error"),
        ] {
            if code & bit != 0 {
                bits.push(what);
            }
        }
        if bits.is_empty() {
            format!("e2fsck exited {}", code)
        } else {
            format!("{} (e2fsck exit {})", bits.join(", "), code)
        }
    }
}

/// Check an ext4 image with the host's `e2fsck`, read-only.
///
/// `-n` answers every question with no, so nothing is repaired and the image is left exactly as
/// the guest left it -- which is what makes the check safe to run against an image someone is
/// still investigating. It also means a dirty journal is reported rather than replayed, since
/// replaying it would be a write; the unreplayed journal itself is a finding worth seeing.
///
/// `-f` forces the check: the superblock's clean flag is set by whoever wrote the filesystem, so
/// trusting it here would skip the check precisely when the writer is the thing under test.
pub fn fsck(image: &Path) -> anyhow::Result<FsckReport> {
    let mut last_err = None;
    for prog in E2FSCK_CANDIDATES {
        let out = match std::process::Command::new(prog)
            .arg("-f")
            .arg("-n")
            .arg(image)
            .output()
        {
            Ok(out) => out,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(e).with_context(|| format!("failed to run {}", prog)),
        };

        let mut output = String::from_utf8_lossy(&out.stdout).into_owned();
        output.push_str(&String::from_utf8_lossy(&out.stderr));
        return Ok(FsckReport {
            code: out.status.code(),
            output,
        });
    }
    Err(anyhow::anyhow!(
        "could not find e2fsck (tried {}): {}",
        E2FSCK_CANDIDATES.join(", "),
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "not found".to_string())
    ))
}

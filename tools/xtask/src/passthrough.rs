use std::path::Path;

use anyhow::{bail, Context};

const DISPLAY_CLASS: u32 = 0x03;

fn vfio_bound(sysfs: &Path) -> anyhow::Result<Vec<String>> {
    let dir = sysfs.join("bus/pci/drivers/vfio-pci");
    let mut devs = vec![];
    for entry in std::fs::read_dir(&dir).with_context(|| {
        format!(
            "cannot read {}; is the vfio-pci driver loaded?",
            dir.display()
        )
    })? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        // The driver directory also holds bind/unbind/new_id and friends.
        if parse_address(&name).is_some() {
            devs.push(name);
        }
    }
    devs.sort();
    Ok(devs)
}

/// Normalize `bb:dd.f` or `dddd:bb:dd.f` to the latter.
fn parse_address(addr: &str) -> Option<String> {
    let hex = |s: &str, len: usize| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit());
    let (domain, rest) = match addr.matches(':').count() {
        1 => ("0000", addr),
        2 => addr.split_once(':')?,
        _ => return None,
    };
    let (bus, devfn) = rest.split_once(':')?;
    let (dev, func) = devfn.split_once('.')?;
    let ok =
        hex(domain, 4) && hex(bus, 2) && hex(dev, 2) && matches!(func.as_bytes(), [b'0'..=b'7']);
    ok.then(|| format!("{}:{}:{}.{}", domain, bus, dev, func).to_lowercase())
}

fn base_class(sysfs: &Path, addr: &str) -> Option<u32> {
    let path = sysfs.join("bus/pci/devices").join(addr).join("class");
    let class = std::fs::read_to_string(path).ok()?;
    let class = u32::from_str_radix(class.trim().trim_start_matches("0x"), 16).ok()?;
    Some(class >> 16)
}

/// Resolve a `--passthrough` argument to the full PCI address of a vfio-pci bound device.
pub fn resolve(spec: &str, sysfs: &Path) -> anyhow::Result<String> {
    let bound = vfio_bound(sysfs)?;
    if spec != "gpu" {
        let Some(addr) = parse_address(spec) else {
            bail!("invalid PCI address '{spec}'; expected bb:dd.f or dddd:bb:dd.f");
        };
        if !bound.contains(&addr) {
            bail!("PCI device {addr} is not bound to vfio-pci");
        }
        return Ok(addr);
    }

    let mut gpus: Vec<_> = bound
        .iter()
        .filter(|a| base_class(sysfs, a) == Some(DISPLAY_CLASS))
        .cloned()
        .collect();
    match gpus.len() {
        1 => Ok(gpus.remove(0)),
        0 if bound.is_empty() => {
            bail!("no vfio-pci bound display device found: no devices are bound to vfio-pci")
        }
        0 => bail!(
            "no vfio-pci bound display device found; devices bound to vfio-pci: {}",
            bound.join(", ")
        ),
        _ => bail!(
            "multiple vfio-pci bound display devices found: {}; name one with --passthrough \
             <address>",
            gpus.join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    struct Fake(PathBuf);

    impl Fake {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("xtask-passthrough-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("bus/pci/devices")).unwrap();
            std::fs::create_dir_all(root.join("bus/pci/drivers/vfio-pci")).unwrap();
            std::fs::write(root.join("bus/pci/drivers/vfio-pci/new_id"), "").unwrap();
            Self(root)
        }

        fn device(&self, addr: &str, class: &str, vfio: bool) {
            let dev = self.0.join("bus/pci/devices").join(addr);
            std::fs::create_dir_all(&dev).unwrap();
            std::fs::write(dev.join("class"), format!("{class}\n")).unwrap();
            if vfio {
                let link = self.0.join("bus/pci/drivers/vfio-pci").join(addr);
                std::os::unix::fs::symlink(&dev, link).unwrap();
            }
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn one_display_device() {
        let f = Fake::new("one");
        f.device("0000:0a:00.0", "0x030000", true);
        f.device("0000:0a:00.1", "0x040300", true);
        f.device("0000:03:00.0", "0x030000", false);
        assert_eq!(resolve("gpu", &f.0).unwrap(), "0000:0a:00.0");
    }

    #[test]
    fn no_display_device() {
        let f = Fake::new("none");
        f.device("0000:0a:00.1", "0x040300", true);
        let err = resolve("gpu", &f.0).unwrap_err().to_string();
        assert!(err.contains("no vfio-pci bound display device"));
        assert!(err.contains("0000:0a:00.1"));

        let f = Fake::new("empty");
        let err = resolve("gpu", &f.0).unwrap_err().to_string();
        assert!(err.contains("no devices are bound"));
    }

    #[test]
    fn several_display_devices() {
        let f = Fake::new("several");
        f.device("0000:0a:00.0", "0x030000", true);
        f.device("0000:0b:00.0", "0x038000", true);
        let err = resolve("gpu", &f.0).unwrap_err().to_string();
        assert!(err.contains("0000:0a:00.0") && err.contains("0000:0b:00.0"));
        assert!(err.contains("--passthrough <address>"));
    }

    #[test]
    fn explicit_address() {
        let f = Fake::new("explicit");
        f.device("0000:0a:00.0", "0x030000", true);
        f.device("0000:0b:00.0", "0x030000", true);
        assert_eq!(resolve("0a:00.0", &f.0).unwrap(), "0000:0a:00.0");
        assert_eq!(resolve("0000:0b:00.0", &f.0).unwrap(), "0000:0b:00.0");
        assert!(resolve("zz:00.0", &f.0).is_err());
    }

    #[test]
    fn explicit_address_not_bound() {
        let f = Fake::new("unbound");
        f.device("0000:0a:00.0", "0x030000", true);
        f.device("0000:0c:00.0", "0x030000", false);
        let err = resolve("0c:00.0", &f.0).unwrap_err().to_string();
        assert!(err.contains("not bound to vfio-pci"));
    }

    #[test]
    #[ignore]
    fn real_host() {
        let addr = resolve("gpu", Path::new("/sys")).unwrap();
        println!("-device vfio-pci,host={addr}");
    }
}

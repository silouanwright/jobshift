use crate::config::{GpuConfig, GpuProviderKind, parse_size_bytes};
use crate::error::{Error, Result};
use crate::system::LinuxSystem;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuVendor {
    Amd,
    Nvidia,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VramInfo {
    pub index: usize,
    pub vendor: GpuVendor,
    pub provider: String,
    pub dmem_region: Option<String>,
    pub total_bytes: u64,
    pub used_bytes: u64,
}

impl VramInfo {
    pub fn free_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.used_bytes)
    }

    pub fn visibility_env(&self) -> Vec<(String, String)> {
        let idx = self.index.to_string();
        match self.vendor {
            GpuVendor::Amd => vec![
                ("ROCR_VISIBLE_DEVICES".into(), idx.clone()),
                ("HIP_VISIBLE_DEVICES".into(), idx),
            ],
            GpuVendor::Nvidia => vec![("CUDA_VISIBLE_DEVICES".into(), idx)],
        }
    }
}

pub trait GpuProvider {
    fn list_gpus(&self) -> Vec<VramInfo>;

    fn vram(&self) -> Option<VramInfo> {
        self.select_gpu(None)
    }

    fn select_gpu(&self, selector: Option<&str>) -> Option<VramInfo> {
        let gpus = self.list_gpus();
        select_from_devices(&gpus, selector)
    }
}

pub fn select_from_devices(gpus: &[VramInfo], selector: Option<&str>) -> Option<VramInfo> {
    if gpus.is_empty() {
        return None;
    }
    match selector.map(str::trim) {
        None | Some("") | Some("auto") => gpus
            .iter()
            .max_by_key(|g| (g.free_bytes(), g.total_bytes))
            .cloned(),
        Some(idx_str) => {
            let idx = idx_str.parse::<usize>().ok()?;
            gpus.iter().find(|g| g.index == idx).cloned()
        }
    }
}

#[derive(Debug, Clone)]
pub struct LinuxGpuProvider {
    cfg: GpuConfig,
}

impl LinuxGpuProvider {
    pub fn new(cfg: GpuConfig) -> Self {
        Self { cfg }
    }

    fn read_amd_all(&self) -> Vec<VramInfo> {
        let dmem_regions = read_dmem_capacity(Path::new("/sys/fs/cgroup/dmem.capacity"));
        if let Some(ref dev) = self.cfg.sysfs_device {
            return read_amd_device(dev, 0, &dmem_regions).into_iter().collect();
        }
        let drm = Path::new("/sys/class/drm");
        let Ok(entries) = fs::read_dir(drm) else {
            return Vec::new();
        };
        let mut cards: Vec<(usize, PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let suffix = name.strip_prefix("card")?;
                if suffix.contains('-') {
                    return None;
                }
                let card_num = suffix.parse::<usize>().ok()?;
                Some((card_num, entry.path().join("device")))
            })
            .collect();
        cards.sort_by_key(|(n, _)| *n);

        // Sort discrete GPUs (larger VRAM first) so ROCm index 0 matches the primary dGPU when present,
        // while still exposing all cards for explicit multi-GPU selection.
        let mut raw: Vec<VramInfo> = cards
            .iter()
            .filter_map(|(_, dev)| read_amd_device(dev, 0, &dmem_regions))
            .collect();
        raw.sort_by_key(|b| std::cmp::Reverse(b.total_bytes));
        for (idx, item) in raw.iter_mut().enumerate() {
            item.index = idx;
        }
        raw
    }

    fn read_nvidia_all(&self) -> Vec<VramInfo> {
        let out = Command::new("nvidia-smi")
            .args([
                "--query-gpu=index,memory.total,memory.used",
                "--format=csv,noheader,nounits",
            ])
            .output();
        let Ok(out) = out else {
            return Vec::new();
        };
        if !out.status.success() {
            return Vec::new();
        }
        parse_nvidia_smi_csv(&String::from_utf8_lossy(&out.stdout))
    }
}

impl GpuProvider for LinuxGpuProvider {
    fn list_gpus(&self) -> Vec<VramInfo> {
        match self.cfg.provider {
            GpuProviderKind::None => Vec::new(),
            GpuProviderKind::Amd => self.read_amd_all(),
            GpuProviderKind::Nvidia => self.read_nvidia_all(),
            GpuProviderKind::Auto => {
                let amd = self.read_amd_all();
                if !amd.is_empty() {
                    amd
                } else {
                    self.read_nvidia_all()
                }
            }
        }
    }
}

fn read_amd_device(
    dev: &Path,
    index: usize,
    dmem_regions: &BTreeMap<String, u64>,
) -> Option<VramInfo> {
    let total = fs::read_to_string(dev.join("mem_info_vram_total"))
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    let used = fs::read_to_string(dev.join("mem_info_vram_used"))
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    if total == 0 {
        return None;
    }
    let pci_slot = fs::canonicalize(dev)
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    let dmem_region = pci_slot
        .as_deref()
        .map(|slot| format!("drm/{slot}/vram"))
        .filter(|region| dmem_regions.contains_key(region));
    Some(VramInfo {
        index,
        vendor: GpuVendor::Amd,
        provider: "amd-sysfs".to_string(),
        dmem_region,
        total_bytes: total,
        used_bytes: used,
    })
}

pub fn read_dmem_capacity(path: &Path) -> BTreeMap<String, u64> {
    let Ok(text) = fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    parse_dmem_capacity(&text)
}

pub fn parse_dmem_capacity(content: &str) -> BTreeMap<String, u64> {
    let mut map = BTreeMap::new();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(region), Some(bytes_s)) = (parts.next(), parts.next())
            && let Ok(bytes) = bytes_s.parse::<u64>()
        {
            map.insert(region.to_string(), bytes);
        }
    }
    map
}

pub fn parse_nvidia_smi_csv(stdout: &str) -> Vec<VramInfo> {
    let mut list = Vec::new();
    for (fallback_idx, line) in stdout.lines().enumerate() {
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        let (index, total_mib, used_mib): (usize, u64, u64) = match parts.as_slice() {
            [idx_s, tot_s, used_s] => {
                let (Ok(i), Ok(t), Ok(u)) = (
                    idx_s.parse::<usize>(),
                    tot_s.parse::<u64>(),
                    used_s.parse::<u64>(),
                ) else {
                    continue;
                };
                (i, t, u)
            }
            [tot_s, used_s] => {
                let (Ok(t), Ok(u)) = (tot_s.parse::<u64>(), used_s.parse::<u64>()) else {
                    continue;
                };
                (fallback_idx, t, u)
            }
            _ => continue,
        };
        list.push(VramInfo {
            index,
            vendor: GpuVendor::Nvidia,
            provider: "nvidia-smi".to_string(),
            dmem_region: None,
            total_bytes: total_mib * 1024 * 1024,
            used_bytes: used_mib * 1024 * 1024,
        });
    }
    list
}

pub fn pytorch_alloc_conf(
    need_bytes: u64,
    total_bytes: u64,
    existing: Option<&str>,
) -> Result<String> {
    if total_bytes == 0 {
        return Err(Error::Usage("GPU reported 0 bytes total VRAM".into()));
    }
    let fraction = (need_bytes as f64 / total_bytes as f64).clamp(0.01, 1.0);
    // Avoid `expandable_segments:True`: on RDNA 4 (gfx1201) + ROCm 7.1 it can
    // silently corrupt tensors (e.g. all-zero outputs) after allocator churn.
    let mut conf = format!("per_process_memory_fraction:{fraction:.3}");
    if let Some(prev) = existing
        && !prev.trim().is_empty()
    {
        conf.push(',');
        conf.push_str(prev.trim());
    }
    Ok(conf)
}

pub fn default_docker_host() -> String {
    std::env::var("DOCKER_HOST").unwrap_or_else(|_| {
        let rootless = PathBuf::from(format!("/run/user/{}/docker.sock", LinuxSystem::uid()));
        if rootless.exists() {
            format!("unix://{}", rootless.display())
        } else {
            "unix:///var/run/docker.sock".to_string()
        }
    })
}

pub fn container_state(name: &str) -> Option<String> {
    let out = Command::new("docker")
        .args(["inspect", "-f", "{{.State.Status}}", name])
        .env("DOCKER_HOST", default_docker_host())
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

pub fn docker_cmd(args: &[&str]) -> Result<()> {
    let out = Command::new("docker")
        .args(args)
        .env("DOCKER_HOST", default_docker_host())
        .output()?;
    if !out.status.success() {
        return Err(Error::CommandFailed {
            cmd: format!("docker {}", args.join(" ")),
            detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(())
}

pub fn desktop_reserve_bytes(cfg: &GpuConfig) -> Result<u64> {
    parse_size_bytes(&cfg.desktop_reserve)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nvidia_smi_and_selects_auto_or_explicit_gpu() {
        let csv = "0, 8192, 7000\n1, 24576, 1024\n";
        let gpus = parse_nvidia_smi_csv(csv);
        assert_eq!(gpus.len(), 2);

        let auto = select_from_devices(&gpus, Some("auto")).unwrap();
        assert_eq!(auto.index, 1);
        assert_eq!(
            auto.visibility_env(),
            vec![("CUDA_VISIBLE_DEVICES".into(), "1".into())]
        );

        let explicit = select_from_devices(&gpus, Some("0")).unwrap();
        assert_eq!(explicit.index, 0);
    }

    #[test]
    fn parses_dmem_capacity_regions() {
        let raw = "drm/0000:03:00.0/vram 17095983104\ndrm/0000:0d:00.0/vram 536870912\n";
        let map = parse_dmem_capacity(raw);
        assert_eq!(map.get("drm/0000:03:00.0/vram"), Some(&17_095_983_104));
        assert_eq!(map.get("drm/0000:0d:00.0/vram"), Some(&536_870_912));
    }

    #[test]
    fn computes_pytorch_alloc_conf_fraction() -> Result<()> {
        let total = 16 * 1024 * 1024 * 1024_u64;
        let need = 6 * 1024 * 1024 * 1024_u64;
        assert_eq!(
            pytorch_alloc_conf(need, total, None)?,
            "per_process_memory_fraction:0.375"
        );
        assert_eq!(
            pytorch_alloc_conf(need, total, Some("max_split_size_mb:128"))?,
            "per_process_memory_fraction:0.375,max_split_size_mb:128"
        );
        Ok(())
    }
}

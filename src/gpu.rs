use crate::config::{GpuConfig, GpuProviderKind, parse_size_bytes};
use crate::error::{Error, Result};
use crate::system::LinuxSystem;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VramInfo {
    pub provider: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
}

impl VramInfo {
    pub fn free_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.used_bytes)
    }
}

pub trait GpuProvider {
    fn vram(&self) -> Option<VramInfo>;
}

#[derive(Debug, Clone)]
pub struct LinuxGpuProvider {
    cfg: GpuConfig,
}

impl LinuxGpuProvider {
    pub fn new(cfg: GpuConfig) -> Self {
        Self { cfg }
    }

    fn read_amd(&self) -> Option<VramInfo> {
        if let Some(ref dev) = self.cfg.sysfs_device {
            return read_amd_device(dev);
        }
        // Pick the DRM device with the largest VRAM so a dGPU wins over an iGPU.
        let drm = Path::new("/sys/class/drm");
        let entries = fs::read_dir(drm).ok()?;
        let mut best: Option<VramInfo> = None;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("card") || name.contains('-') {
                continue;
            }
            let dev = entry.path().join("device");
            if let Some(info) = read_amd_device(&dev) {
                let replace = best
                    .as_ref()
                    .is_none_or(|b| info.total_bytes > b.total_bytes);
                if replace {
                    best = Some(info);
                }
            }
        }
        best
    }

    fn read_nvidia(&self) -> Option<VramInfo> {
        let out = Command::new("nvidia-smi")
            .args([
                "--query-gpu=memory.total,memory.used",
                "--format=csv,noheader,nounits",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_nvidia_smi_csv(&String::from_utf8_lossy(&out.stdout))
    }
}

impl GpuProvider for LinuxGpuProvider {
    fn vram(&self) -> Option<VramInfo> {
        match self.cfg.provider {
            GpuProviderKind::None => None,
            GpuProviderKind::Amd => self.read_amd(),
            GpuProviderKind::Nvidia => self.read_nvidia(),
            GpuProviderKind::Auto => self.read_amd().or_else(|| self.read_nvidia()),
        }
    }
}

fn read_amd_device(dev: &Path) -> Option<VramInfo> {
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
    Some(VramInfo {
        provider: "amd-sysfs".to_string(),
        total_bytes: total,
        used_bytes: used,
    })
}

pub fn parse_nvidia_smi_csv(stdout: &str) -> Option<VramInfo> {
    let mut best: Option<VramInfo> = None;
    for line in stdout.lines() {
        let mut parts = line.split(',').map(str::trim);
        let total_mib: u64 = parts.next()?.parse().ok()?;
        let used_mib: u64 = parts.next()?.parse().ok()?;
        let info = VramInfo {
            provider: "nvidia-smi".to_string(),
            total_bytes: total_mib.saturating_mul(1024 * 1024),
            used_bytes: used_mib.saturating_mul(1024 * 1024),
        };
        if best
            .as_ref()
            .is_none_or(|b| info.total_bytes > b.total_bytes)
        {
            best = Some(info);
        }
    }
    best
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
    let mut conf = format!("per_process_memory_fraction:{fraction:.3},expandable_segments:True");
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
    fn parses_nvidia_smi_and_picks_largest_gpu() {
        let csv = "4096, 512\n24576, 1024\n";
        let info = parse_nvidia_smi_csv(csv).unwrap();
        assert_eq!(info.provider, "nvidia-smi");
        assert_eq!(info.total_bytes, 24576 * 1024 * 1024);
        assert_eq!(info.used_bytes, 1024 * 1024 * 1024);
    }

    #[test]
    fn computes_pytorch_alloc_conf_fraction() -> Result<()> {
        let total = 16 * 1024 * 1024 * 1024_u64;
        let need = 6 * 1024 * 1024 * 1024_u64;
        assert_eq!(
            pytorch_alloc_conf(need, total, None)?,
            "per_process_memory_fraction:0.375,expandable_segments:True"
        );
        assert_eq!(
            pytorch_alloc_conf(need, total, Some("max_split_size_mb:128"))?,
            "per_process_memory_fraction:0.375,expandable_segments:True,max_split_size_mb:128"
        );
        Ok(())
    }
}

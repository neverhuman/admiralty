//! Host resource guard enforcing CPU load, available memory, and free disk floors.
//!
//! Aligns with `captains/COMMON.md` launch guards (1-min load <= 85% CPUs,
//! `MemAvailable` >= 20 GiB, free disk >= 50 GiB by default) and accepts an
//! injectable [`HostProbe`] for deterministic offline testing.

use crate::config::HostConfig;
use admiralty_core::{harness::HarnessHostCapacity, interfaces::DecimalU64};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostTelemetry {
    /// 1-minute load average multiplied by 100 (e.g. `12.34` -> `1234`).
    pub load_avg_1m_x100: u32,
    pub cpu_count: u16,
    pub mem_available_bytes: u64,
    pub disk_free_bytes: u64,
}

pub trait HostProbe: Send + Sync {
    fn sample(&self, disk_path: &Path) -> Result<HostTelemetry, String>;
}

/// Real OS host probe reading `/proc/loadavg`, `/proc/meminfo` (on Linux), and
/// `statvfs` (on Unix).
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemHostProbe;

impl HostProbe for SystemHostProbe {
    fn sample(&self, disk_path: &Path) -> Result<HostTelemetry, String> {
        let cpu_count = std::thread::available_parallelism()
            .map(|n| u16::try_from(n.get()).unwrap_or(u16::MAX))
            .unwrap_or(1)
            .max(1);
        let load_avg_1m_x100 = read_linux_loadavg_x100().unwrap_or(0);
        let mem_available_bytes = read_linux_mem_available_bytes().unwrap_or(u64::MAX);
        let disk_free_bytes = read_disk_free_bytes(disk_path).unwrap_or(u64::MAX);
        Ok(HostTelemetry {
            load_avg_1m_x100,
            cpu_count,
            mem_available_bytes,
            disk_free_bytes,
        })
    }
}

/// Deterministic mock probe for offline unit and integration tests.
#[derive(Clone, Debug)]
pub struct MockHostProbe {
    telemetry: Arc<std::sync::Mutex<HostTelemetry>>,
}

impl MockHostProbe {
    pub fn new(telemetry: HostTelemetry) -> Self {
        Self {
            telemetry: Arc::new(std::sync::Mutex::new(telemetry)),
        }
    }

    pub fn healthy() -> Self {
        Self::new(HostTelemetry {
            load_avg_1m_x100: 100,
            cpu_count: 16,
            mem_available_bytes: 64 * 1024 * 1024 * 1024,
            disk_free_bytes: 200 * 1024 * 1024 * 1024,
        })
    }

    pub fn set(&self, next: HostTelemetry) {
        if let Ok(mut guard) = self.telemetry.lock() {
            *guard = next;
        }
    }
}

impl HostProbe for MockHostProbe {
    fn sample(&self, _disk_path: &Path) -> Result<HostTelemetry, String> {
        self.telemetry
            .lock()
            .map(|guard| guard.clone())
            .map_err(|_| "mock host probe mutex poisoned".to_owned())
    }
}

pub struct HostGuard {
    config: HostConfig,
    disk_path: PathBuf,
    probe: Arc<dyn HostProbe>,
}

impl HostGuard {
    pub fn new(config: HostConfig, disk_path: PathBuf, probe: Arc<dyn HostProbe>) -> Self {
        Self {
            config,
            disk_path,
            probe,
        }
    }

    pub fn system(config: HostConfig, disk_path: PathBuf) -> Self {
        Self::new(config, disk_path, Arc::new(SystemHostProbe))
    }

    pub fn config(&self) -> &HostConfig {
        &self.config
    }

    pub fn disk_free_bytes(&self, path: &Path) -> Option<u64> {
        self.probe.sample(path).ok().map(|t| t.disk_free_bytes)
    }

    pub fn evaluate(&self, active_workers: u16) -> HarnessHostCapacity {
        let mut degraded_reasons = Vec::new();
        let telemetry = match self.probe.sample(&self.disk_path) {
            Ok(t) => t,
            Err(err) => {
                degraded_reasons.push(format!("host probe error: {err}"));
                return HarnessHostCapacity {
                    max_workers: self.config.max_workers,
                    active_workers,
                    load_avg_1m_x100: 0,
                    cpu_count: 1,
                    max_load_percent: self.config.max_load_percent,
                    mem_available_bytes: DecimalU64::new(0),
                    min_free_memory_bytes: DecimalU64::new(self.config.min_free_memory_bytes),
                    disk_free_bytes: DecimalU64::new(0),
                    min_free_disk_bytes: DecimalU64::new(self.config.min_free_disk_bytes),
                    healthy: false,
                    degraded_reasons,
                };
            }
        };

        let cpu_count = telemetry.cpu_count.max(1);
        let max_load_x100 =
            u32::from(cpu_count).saturating_mul(u32::from(self.config.max_load_percent));
        if telemetry.load_avg_1m_x100 > max_load_x100 {
            degraded_reasons.push(format!(
                "1m load {}.{:02} exceeds {}% of {} CPUs",
                telemetry.load_avg_1m_x100 / 100,
                telemetry.load_avg_1m_x100 % 100,
                self.config.max_load_percent,
                cpu_count,
            ));
        }
        if telemetry.mem_available_bytes < self.config.min_free_memory_bytes {
            degraded_reasons.push(format!(
                "available memory {} MiB below {} MiB floor",
                telemetry.mem_available_bytes / (1024 * 1024),
                self.config.min_free_memory_bytes / (1024 * 1024),
            ));
        }
        if telemetry.disk_free_bytes < self.config.min_free_disk_bytes {
            degraded_reasons.push(format!(
                "free disk {} MiB below {} MiB floor",
                telemetry.disk_free_bytes / (1024 * 1024),
                self.config.min_free_disk_bytes / (1024 * 1024),
            ));
        }

        HarnessHostCapacity {
            max_workers: self.config.max_workers,
            active_workers,
            load_avg_1m_x100: telemetry.load_avg_1m_x100,
            cpu_count,
            max_load_percent: self.config.max_load_percent,
            mem_available_bytes: DecimalU64::new(telemetry.mem_available_bytes),
            min_free_memory_bytes: DecimalU64::new(self.config.min_free_memory_bytes),
            disk_free_bytes: DecimalU64::new(telemetry.disk_free_bytes),
            min_free_disk_bytes: DecimalU64::new(self.config.min_free_disk_bytes),
            healthy: degraded_reasons.is_empty(),
            degraded_reasons,
        }
    }

    pub fn can_launch(&self, active_workers: u16) -> bool {
        if active_workers >= self.config.max_workers {
            return false;
        }
        self.evaluate(active_workers).healthy
    }
}

pub(crate) fn parse_loadavg_x100(content: &str) -> Option<u32> {
    let first = content.split_whitespace().next()?;
    let (whole_str, frac_str) = match first.split_once('.') {
        Some((w, f)) => (w, f),
        None => (first, ""),
    };
    let whole: u32 = whole_str.parse().ok()?;
    let mut frac_digits = frac_str.chars().take(2).collect::<String>();
    while frac_digits.len() < 2 {
        frac_digits.push('0');
    }
    let frac: u32 = frac_digits.parse().ok()?;
    whole.checked_mul(100)?.checked_add(frac)
}

pub(crate) fn parse_meminfo_available_bytes(content: &str) -> Option<u64> {
    let mut mem_free: Option<u64> = None;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:")
            && let Some(kb) = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
        {
            return kb.checked_mul(1024);
        }
        if let Some(rest) = line.strip_prefix("MemFree:")
            && let Some(kb) = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
        {
            mem_free = kb.checked_mul(1024);
        }
    }
    mem_free
}

fn read_linux_loadavg_x100() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let raw = fs::read_to_string("/proc/loadavg").ok()?;
        parse_loadavg_x100(&raw)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn read_linux_mem_available_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let raw = fs::read_to_string("/proc/meminfo").ok()?;
        parse_meminfo_available_bytes(&raw)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn read_disk_free_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        let existing = if path.exists() {
            path
        } else {
            path.parent().unwrap_or_else(|| Path::new("/"))
        };
        let stat = rustix::fs::statvfs(existing).ok()?;
        Some(stat.f_bavail.saturating_mul(stat.f_frsize))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_host_config() -> HostConfig {
        HostConfig {
            max_workers: 4,
            max_load_percent: 85,
            min_free_memory_bytes: 20 * 1024 * 1024 * 1024,
            min_free_disk_bytes: 50 * 1024 * 1024 * 1024,
            launch_wrapper: Vec::new(),
        }
    }

    #[test]
    fn parses_proc_loadavg_and_meminfo_precisely() {
        assert_eq!(parse_loadavg_x100("3.45 2.10 1.00 1/512 999\n"), Some(345));
        assert_eq!(parse_loadavg_x100("0.5 0.1 0.1"), Some(50));
        assert_eq!(parse_loadavg_x100("14"), Some(1400));

        let meminfo = "MemTotal:       65536000 kB\nMemFree:        10000000 kB\nMemAvailable:   32000000 kB\n";
        assert_eq!(
            parse_meminfo_available_bytes(meminfo),
            Some(32_000_000 * 1024)
        );
    }

    #[test]
    fn host_guard_flags_overload_low_memory_and_low_disk() {
        let probe = Arc::new(MockHostProbe::new(HostTelemetry {
            load_avg_1m_x100: 1500, // 15.00 > 85% of 16 (13.60)
            cpu_count: 16,
            mem_available_bytes: 10 * 1024 * 1024 * 1024,
            disk_free_bytes: 20 * 1024 * 1024 * 1024,
        }));
        let guard = HostGuard::new(test_host_config(), PathBuf::from("/tmp"), probe.clone());
        let cap = guard.evaluate(1);
        assert!(!cap.healthy);
        assert_eq!(cap.degraded_reasons.len(), 3);
        assert!(!guard.can_launch(1));

        probe.set(HostTelemetry {
            load_avg_1m_x100: 400,
            cpu_count: 16,
            mem_available_bytes: 32 * 1024 * 1024 * 1024,
            disk_free_bytes: 100 * 1024 * 1024 * 1024,
        });
        assert!(guard.evaluate(1).healthy);
        assert!(guard.can_launch(3));
        assert!(!guard.can_launch(4)); // at max_workers
    }
}

//! What a machine reports about itself: load, memory, disk and traffic totals.
use std::{path::Path, time::Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sysinfo::{Networks, System};

#[derive(Clone, Serialize, Deserialize)]
pub struct Metrics {
    pub cpu: f32,
    pub mem_used: u64,
    pub mem_total: u64,
    pub disk_free: u64,
    pub disk_total: Option<u64>,
    pub uptime: u64,
    pub rx: Option<u64>,
    pub tx: Option<u64>,
}

pub struct Sampler {
    sys: System,
    net: Option<Networks>,
    previous: Instant,
}

impl Sampler {
    pub fn new() -> Result<Self> {
        let mut sys = System::new()?;
        sys.refresh_cpu_usage();
        Ok(Self {
            sys,
            net: Networks::new_with_refreshed_list().ok(),
            previous: Instant::now(),
        })
    }

    pub fn sample(&mut self, root: &Path) -> Result<Metrics> {
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        let seconds = self.previous.elapsed().as_secs_f64();
        self.previous = Instant::now();
        // Interface names and addresses never leave the machine.
        let rates = self.net.as_mut().and_then(|net| {
            net.refresh(true);
            let mut totals = (0u64, 0u64);
            let mut any = false;
            for (name, data) in net.iter() {
                let name = name.to_string_lossy();
                if matches!(name.as_ref(), "lo" | "lo0") || name.starts_with("Loopback") {
                    continue;
                }
                any = true;
                totals.0 = totals.0.saturating_add(data.received());
                totals.1 = totals.1.saturating_add(data.transmitted());
            }
            (any && seconds > 0.).then(|| {
                (
                    (totals.0 as f64 / seconds) as u64,
                    (totals.1 as f64 / seconds) as u64,
                )
            })
        });
        Ok(Metrics {
            cpu: self.sys.global_cpu_usage().clamp(0., 100.),
            mem_used: self.sys.used_memory(),
            mem_total: self.sys.total_memory(),
            disk_free: fs2::available_space(root)?,
            disk_total: fs2::total_space(root).ok(),
            uptime: System::uptime().unwrap_or_default(),
            rx: rates.map(|v| v.0),
            tx: rates.map(|v| v.1),
        })
    }
}

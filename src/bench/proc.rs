//! Resource use, read from /proc.
use std::{collections::{HashMap, HashSet}, fs};

/// Fields of /proc/PID/stat after the name, which may itself contain spaces and brackets.
fn stat(pid: u32) -> Option<Vec<String>> {
    let s = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(s.rsplit_once(')')?.1.split_whitespace().map(str::to_string).collect())
}

/// Every living process below `root`, not counting `root`.
pub fn descendants(root: u32) -> HashSet<u32> {
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    for e in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse().ok()) else { continue };
        if let Some(f) = stat(pid) { if f[0] != "Z" { kids.entry(f[1].parse().unwrap_or(0)).or_default().push(pid); } }
    }
    let (mut out, mut todo) = (HashSet::new(), vec![root]);
    while let Some(p) = todo.pop() { for k in kids.get(&p).into_iter().flatten() { if out.insert(*k) { todo.push(*k); } } }
    out
}

#[derive(Default, Clone)]
pub struct Usage { cpu: HashMap<u32, u64>, gpu: HashMap<String, u64>, busy: u64 }

pub fn usage(pids: &HashSet<u32>) -> Usage {
    let mut u = Usage { busy: busy(), ..Default::default() };
    for p in pids {
        // Own time plus that of finished children it has waited for.
        if let Some(f) = stat(*p) { u.cpu.insert(*p, f[11..15].iter().filter_map(|v| v.parse::<u64>().ok()).sum()); }
        for e in fs::read_dir(format!("/proc/{p}/fdinfo")).into_iter().flatten().flatten() {
            if let Some((k, ns)) = fs::read_to_string(e.path()).ok().as_deref().and_then(gpu) { u.gpu.insert(k, ns); }
        }
    }
    u
}

/// Several descriptors, even across processes, can share one GPU client, so key by client.
fn gpu(s: &str) -> Option<(String, u64)> {
    let get = |k: &str| s.lines().find_map(|l| l.strip_prefix(k).map(str::trim));
    let id = get("drm-client-id:")?;
    let mut any = false;
    let ns = s.lines().filter(|l| l.starts_with("drm-engine-") && !l.starts_with("drm-engine-capacity-"))
        .filter_map(|l| l.split_once(':')?.1.trim().strip_suffix("ns")?.trim().parse::<u64>().ok()).inspect(|_| any = true).sum();
    any.then(|| (format!("{}/{id}", get("drm-pdev:").unwrap_or("")), ns))
}

/// Ticks all processors together have spent working.
fn busy() -> u64 {
    let s = fs::read_to_string("/proc/stat").unwrap_or_default();
    let v: Vec<u64> = s.lines().next().unwrap_or("").split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    // user nice system (idle iowait) irq softirq steal
    v.iter().enumerate().filter(|(i, _)| matches!(i, 0..=2 | 5..=7)).map(|(_, x)| x).sum()
}

impl Usage {
    /// Milliseconds of processor time used by the application since `old`.
    pub fn cpu_ms(&self, old: &Usage) -> f64 { ms(self.cpu.iter().map(|(p, t)| t.saturating_sub(old.cpu.get(p).copied().unwrap_or(0))).sum()) }
    pub fn busy_ms(&self, old: &Usage) -> f64 { ms(self.busy.saturating_sub(old.busy)) }
    /// None when the driver does not report it (NVIDIA's own driver does not).
    pub fn gpu_ms(&self, old: &Usage) -> Option<f64> {
        (!self.gpu.is_empty()).then(|| self.gpu.iter().map(|(k, t)| t.saturating_sub(old.gpu.get(k).copied().unwrap_or(0))).sum::<u64>() as f64 / 1e6)
    }
}
fn ms(ticks: u64) -> f64 { ticks as f64 * 1000.0 / rustix::param::clock_ticks_per_second() as f64 }

/// Memory with shared pages split fairly between the processes sharing them.
pub fn memory_mb(pids: &HashSet<u32>) -> f64 {
    let kb: u64 = pids.iter().filter_map(|p| fs::read_to_string(format!("/proc/{p}/smaps_rollup")).ok()?.lines()
        .find_map(|l| l.strip_prefix("Pss:")?.trim().strip_suffix("kB")?.trim().parse::<u64>().ok())).sum();
    kb as f64 / 1024.0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_gpu_time_per_client() {
        let s = "pos:\t0\ndrm-driver:\ti915\ndrm-client-id:\t7\ndrm-pdev:\t0000:00:02.0\ndrm-engine-render:\t1000 ns\ndrm-engine-copy:\t5 ns\ndrm-engine-capacity-video:\t2\n";
        assert_eq!(gpu(s), Some(("0000:00:02.0/7".into(), 1005)));
        assert_eq!(gpu("drm-driver:\tnvidia-drm\n"), None);
        assert_eq!(gpu("drm-client-id:\t7\n"), None);
    }
    #[test]
    fn finds_children() {
        let mut c = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        assert!(descendants(std::process::id()).contains(&c.id()));
        c.kill().unwrap(); c.wait().unwrap();
    }
}

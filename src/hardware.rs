//! Read-only local hardware observation and conservative starter-model planning.
//! Reports are estimates, not proof that a model fits or actually uses a GPU.
//! Never download or load a model from this module.
use serde::Serialize;
use std::{path::Path, time::Duration};
use tokio::io::AsyncReadExt;

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Gpu {
    pub index: u32,
    pub name: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub compute_capability: String,
    pub driver: String,
    pub mig_mode: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Compute {
    #[serde(rename = "cpu")]
    Cpu,
    #[serde(rename = "gpu-estimate")]
    GpuEstimate,
    #[serde(rename = "none")]
    None,
}

#[derive(Debug, Serialize)]
pub struct Hardware {
    pub os: &'static str,
    pub architecture: &'static str,
    pub logical_cpus: Option<usize>,
    pub inference_build: bool,
    pub cpu_preflight: Option<bool>,
    pub gpu_offload_supported: Option<bool>,
    pub memory_total_bytes: Option<u64>,
    pub memory_available_bytes: Option<u64>,
    pub cgroup_headroom_bytes: Option<u64>,
    pub cgroup_memory_observation: &'static str,
    pub gpu_observation: &'static str,
    pub gpu_visibility_filtered: bool,
    pub gpus: Vec<Gpu>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Profile {
    pub id: &'static str,
    pub model: &'static str,
    pub purpose: &'static str,
    pub parameter_size: &'static str,
    pub quantization: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
    pub min_host_headroom_bytes: u64,
    pub min_gpu_headroom_bytes: u64,
    #[serde(skip)]
    pub registry_path: &'static str,
}

// The initial catalog is intentionally small: these exact GGUF weights are
// the existing real chat and embedding acceptance fixtures. No arbitrary
// registry/model metadata is used to guess what fits or to fetch anything.
pub const PROFILES: [Profile; 2] = [
    Profile {
        id: "chat-small",
        model: "burncloud-smollm2:135m",
        purpose: "chat",
        parameter_size: "135M",
        quantization: "F16",
        bytes: 270_885_952,
        sha256: "f535f83ec568d040f88ddc04a199fa6da90923bbb41d4dcaed02caa924d6ef57",
        min_host_headroom_bytes: 2 * GIB,
        min_gpu_headroom_bytes: 2 * GIB,
        registry_path: "smollm2",
    },
    Profile {
        id: "embedding-small",
        model: "burncloud-minilm:latest",
        purpose: "embedding",
        parameter_size: "22.57M",
        quantization: "F16",
        bytes: 45_949_216,
        sha256: "797b70c4edf85907fe0a49eb85811256f65fa0f7bf52166b147fd16be2be4662",
        min_host_headroom_bytes: GIB,
        min_gpu_headroom_bytes: GIB,
        registry_path: "all-minilm",
    },
];

pub fn profile(id: &str) -> Option<Profile> {
    PROFILES.into_iter().find(|profile| profile.id == id)
}

impl Profile {
    pub fn digest(self) -> String {
        format!("sha256:{}", self.sha256)
    }
    pub fn url(self) -> String {
        format!(
            "https://registry.ollama.ai/v2/library/{}/blobs/sha256:{}",
            self.registry_path, self.sha256
        )
    }
}

#[derive(Debug, Serialize)]
pub struct Recommendation {
    #[serde(flatten)]
    pub profile: Profile,
    pub compute: Compute,
    pub cpu_eligible: bool,
    pub gpu_eligible: bool,
    pub download_url: String,
    pub reason: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub hardware: Hardware,
    pub profiles: Vec<Recommendation>,
    pub scope: &'static str,
}

/// Available memory is a host observation, not a reservation. A visible,
/// finite cgroup constraint can only reduce the observed headroom.
#[cfg(target_os = "linux")]
fn memory_info(text: &str) -> (Option<u64>, Option<u64>) {
    let get = |key: &str| {
        let mut values = text.lines().filter_map(|line| line.strip_prefix(key));
        let value = values.next()?;
        if values.next().is_some() {
            return None;
        }
        let mut fields = value.split_whitespace();
        let kib = fields.next()?.parse::<u64>().ok()?;
        if fields.next()? != "kB" || fields.next().is_some() {
            return None;
        }
        kib.checked_mul(1024)
    };
    let total = get("MemTotal:");
    let available = get("MemAvailable:").filter(|n| total.is_some_and(|t| *n <= t));
    (total, available)
}

#[cfg(target_os = "linux")]
fn cgroup_path(text: &str) -> Option<std::path::PathBuf> {
    use std::path::Component;
    let mut lines = text.lines().filter_map(|line| line.strip_prefix("0::"));
    let path = Path::new(lines.next()?);
    if lines.next().is_some() || !path.is_absolute() {
        return None;
    }
    let mut result = std::path::PathBuf::new();
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(p) => result.push(p),
            _ => return None,
        }
    }
    Some(result)
}

#[cfg(target_os = "linux")]
fn cgroup_headroom(root: &Path, relative: &Path) -> Option<u64> {
    let initial = root.join(relative);
    // No invented constraint if the visible mount does not correspond to the
    // process's cgroup. Check each visible ancestor for tighter finite limits.
    if !initial.is_dir() {
        return None;
    }
    let mut remaining = None;
    for directory in initial.ancestors() {
        if !directory.starts_with(root) {
            break;
        }
        let limit = std::fs::read_to_string(directory.join("memory.max")).ok();
        let usage = std::fs::read_to_string(directory.join("memory.current")).ok();
        if let Some((limit, usage)) = limit
            .as_deref()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .zip(usage.as_deref().and_then(|v| v.trim().parse::<u64>().ok()))
        {
            let available = limit.saturating_sub(usage);
            remaining = Some(remaining.map_or(available, |v: u64| v.min(available)));
        }
    }
    remaining
}

fn parse_gpus(text: &str) -> Option<Vec<Gpu>> {
    let mut devices = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let fields: Vec<_> = line.split(',').map(str::trim).collect();
        let [index, name, total, free, cc, driver, mig] = fields.as_slice() else {
            return None;
        };
        let index = index.parse::<u32>().ok()?;
        let total = total.parse::<u64>().ok()?.checked_mul(MIB)?;
        let free = free.parse::<u64>().ok()?.checked_mul(MIB)?;
        if total == 0
            || free > total
            || name.is_empty()
            || name.len() > 128
            || cc.len() > 16
            || driver.len() > 32
            || mig.len() > 32
            || devices.iter().any(|g: &Gpu| g.index == index)
            || devices.len() >= 64
        {
            return None;
        }
        devices.push(Gpu {
            index,
            name: (*name).into(),
            total_bytes: total,
            free_bytes: free,
            compute_capability: (*cc).into(),
            driver: (*driver).into(),
            mig_mode: (*mig).into(),
        });
    }
    Some(devices)
}

#[cfg(windows)]
const NVIDIA_TOOLS: &[&str] = &[
    r"C:\Windows\System32\nvidia-smi.exe",
    r"C:\Program Files\NVIDIA Corporation\NVSMI\nvidia-smi.exe",
];
#[cfg(not(windows))]
const NVIDIA_TOOLS: &[&str] = &[
    "/usr/bin/nvidia-smi",
    "/usr/local/bin/nvidia-smi",
    "/usr/local/nvidia/bin/nvidia-smi",
];

// Both commands have fixed executable paths, fixed arguments, no stdin and a
// scrubbed process environment. Never invoke a user-supplied PATH or shell.
async fn bounded_probe(tool: &str, args: &[&str], limit: u64, seconds: u64) -> Option<String> {
    tokio::time::timeout(Duration::from_secs(seconds), async {
        let mut command = tokio::process::Command::new(tool);
        command.args(args).env_clear();
        #[cfg(windows)]
        command
            .env("SystemRoot", r"C:\Windows")
            .env("WINDIR", r"C:\Windows")
            .env("PATH", r"C:\Windows\System32")
            .env(
                "PSModulePath",
                r"C:\Windows\System32\WindowsPowerShell\v1.0\Modules",
            );
        #[cfg(not(windows))]
        command.env("PATH", "/usr/bin:/bin").env("LC_ALL", "C");
        let mut child = command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let mut out = Vec::new();
        child
            .stdout
            .take()?
            .take(limit + 1)
            .read_to_end(&mut out)
            .await
            .ok()?;
        if u64::try_from(out.len()).ok()? > limit || !child.wait().await.ok()?.success() {
            return None;
        }
        String::from_utf8(out).ok()
    })
    .await
    .ok()
    .flatten()
}

#[cfg(any(windows, test))]
fn windows_memory_info(text: &str) -> Option<(u64, u64)> {
    // Win32_OperatingSystem returns the two quantities in KiB. Reject
    // localized, partial, repeated, non-numeric and overflowing observations.
    let text = text.trim_end_matches(['\r', '\n']);
    if text.contains(['\r', '\n']) {
        return None;
    }
    let (total, available) = text.split_once(',')?;
    let kib = |value: &str| {
        let value = value.trim();
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        value.parse::<u64>().ok()?.checked_mul(1024)
    };
    let (total, available) = (kib(total)?, kib(available)?);
    (total > 0 && available <= total).then_some((total, available))
}

#[cfg(windows)]
async fn windows_memory() -> Option<(u64, u64)> {
    static PROBE_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let _permit = PROBE_GATE.try_acquire().ok()?;
    let tool = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
    if !Path::new(tool).is_file() {
        return None;
    }
    // The only PowerShell program is this literal, local, read-only CIM query.
    // No profiles, user module path, interpolated command or remote target.
    let script = r"$ErrorActionPreference='Stop'; $m=CimCmdlets\Get-CimInstance -ClassName Win32_OperatingSystem -Property TotalVisibleMemorySize,FreePhysicalMemory; if (@($m).Count -ne 1 -or $null -eq $m.TotalVisibleMemorySize -or $null -eq $m.FreePhysicalMemory) { exit 1 }; [Console]::WriteLine(([string]$m.TotalVisibleMemorySize)+','+([string]$m.FreePhysicalMemory))";
    let text = bounded_probe(
        tool,
        &[
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ],
        256,
        5,
    )
    .await?;
    windows_memory_info(&text)
}

async fn nvidia_gpus() -> (&'static str, Vec<Gpu>) {
    // Bound concurrent local hardware probes, even if multiple browser tabs
    // refresh simultaneously. A busy probe is unknown, not GPU capacity zero.
    static PROBE_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let Ok(_permit) = PROBE_GATE.try_acquire() else {
        return ("nvidia-smi-probe-busy", vec![]);
    };
    // Do not evaluate arbitrary shell commands or a user-provided executable
    // path. Missing drivers/tools are reported as unknown, never fake zero.
    let Some(tool) = NVIDIA_TOOLS
        .iter()
        .copied()
        .find(|p| Path::new(p).is_file())
    else {
        return ("nvidia-smi-unavailable", vec![]);
    };
    let result = bounded_probe(tool, &[
        "--query-gpu=index,name,memory.total,memory.free,compute_cap,driver_version,mig.mode.current",
        "--format=csv,noheader,nounits",
    ], 65_536, 3).await.as_deref().and_then(parse_gpus);
    match result {
        Some(gpus) => ("nvidia-smi-observed", gpus),
        _ => ("nvidia-smi-unavailable-or-invalid", vec![]),
    }
}

fn supported_gpu(gpu: &Gpu, profile: Profile) -> bool {
    let mig = gpu.mig_mode.to_ascii_lowercase();
    let mig = mig.trim_matches(['[', ']']);
    let mig_ok = mig == "disabled"
        || (gpu.compute_capability == "8.9" && matches!(mig, "n/a" | "not supported"));
    // Native compilation and real acceptance infrastructure currently cover
    // these targets; this selection still isn't measured inference/VRAM use.
    matches!(gpu.compute_capability.as_str(), "8.9" | "10.0" | "10.3")
        && mig_ok
        && gpu.free_bytes >= profile.min_gpu_headroom_bytes
}

fn recommend(hardware: &Hardware, profile: Profile) -> Recommendation {
    let cpu_eligible = hardware.inference_build
        && hardware.cpu_preflight == Some(true)
        && hardware
            .memory_available_bytes
            .is_some_and(|v| v >= profile.min_host_headroom_bytes);
    // The runtime can see a different subset of physical devices. Until
    // device selection is explicit, do not automatically choose a card when
    // multiple GPUs or visibility filters make the mapping ambiguous.
    let gpu_eligible = cpu_eligible
        && hardware.gpu_offload_supported == Some(true)
        && !hardware.gpu_visibility_filtered
        && matches!(hardware.gpus.as_slice(), [gpu] if supported_gpu(gpu, profile));
    let (compute, reason) = if gpu_eligible {
        (
            Compute::GpuEstimate,
            "single observed supported NVIDIA GPU has estimated headroom; actual offload still unverified",
        )
    } else if cpu_eligible {
        (
            Compute::Cpu,
            "observed host memory and CPU meet conservative starter estimate; GPU eligibility not established",
        )
    } else {
        (
            Compute::None,
            "inference, CPU or sufficient observable host memory not established",
        )
    };
    Recommendation {
        profile,
        compute,
        cpu_eligible,
        gpu_eligible,
        download_url: profile.url(),
        reason,
    }
}

pub async fn snapshot(gpu_offload_supported: Option<bool>) -> Report {
    #[cfg(target_os = "linux")]
    let (memory_total_bytes, physical_available) = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .map_or((None, None), |s| memory_info(&s));
    #[cfg(target_os = "linux")]
    let cgroup_headroom_bytes = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|s| cgroup_path(&s))
        .and_then(|relative| cgroup_headroom(Path::new("/sys/fs/cgroup"), &relative));
    #[cfg(windows)]
    let (memory_total_bytes, physical_available) = windows_memory()
        .await
        .map_or((None, None), |(total, available)| {
            (Some(total), Some(available))
        });
    #[cfg(not(any(target_os = "linux", windows)))]
    let (memory_total_bytes, physical_available) = (None, None);
    #[cfg(not(target_os = "linux"))]
    let cgroup_headroom_bytes = None;
    let memory_available_bytes = physical_available
        .map(|available| cgroup_headroom_bytes.map_or(available, |limit| available.min(limit)));
    #[cfg(feature = "inference")]
    let cpu_preflight = Some(crate::cpu::require_inference_cpu().is_ok());
    #[cfg(not(feature = "inference"))]
    let cpu_preflight = None;
    let (gpu_observation, gpus) = nvidia_gpus().await;
    let gpu_visibility_filtered = std::env::var_os("CUDA_VISIBLE_DEVICES").is_some()
        || std::env::var_os("NVIDIA_VISIBLE_DEVICES").is_some_and(|v| v != "all");
    let hardware = Hardware {
        os: std::env::consts::OS,
        architecture: std::env::consts::ARCH,
        logical_cpus: std::thread::available_parallelism().ok().map(usize::from),
        inference_build: cfg!(feature = "inference"),
        cpu_preflight,
        gpu_offload_supported,
        memory_total_bytes,
        memory_available_bytes,
        cgroup_headroom_bytes,
        cgroup_memory_observation: if cfg!(windows) {
            "Windows free physical memory observation; job limits are not measured"
        } else if cgroup_headroom_bytes.is_some() {
            "visible finite cgroup headroom applied"
        } else {
            "no accessible finite cgroup limit; host estimate may not reflect quota"
        },
        gpu_observation,
        gpu_visibility_filtered,
        gpus,
    };
    Report {
        profiles: PROFILES
            .into_iter()
            .map(|p| recommend(&hardware, p))
            .collect(),
        hardware,
        scope: "read-only point-in-time host memory and NVIDIA observations; conservative starter estimates, not reservation, disk-capacity guarantee, actual GPU placement, benchmark or general model compatibility",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn memory_and_cgroup_bounds_are_conservative() {
        assert_eq!(
            memory_info("MemTotal: 2048 kB\nMemAvailable: 1024 kB\n"),
            (Some(2 * MIB), Some(MIB))
        );
        assert_eq!(
            memory_info("MemTotal: 1000 kB\nMemAvailable: 2000 kB\n").1,
            None
        );
        assert_eq!(memory_info("MemTotal: 1000 kB\nMemAvailable: 10\n").1, None);
        assert_eq!(
            memory_info("MemTotal: 1000 kB\nMemAvailable: 10 kB\nMemAvailable: 20 kB\n").1,
            None
        );
        assert_eq!(cgroup_path("0::/child\n"), Some("child".into()));
        assert!(cgroup_path("0::/../escape").is_none());
        let tmp = tempfile::tempdir().unwrap();
        let child = tmp.path().join("child");
        std::fs::create_dir(&child).unwrap();
        for (dir, limit, used) in [
            (tmp.path(), "2048", "1536"),
            (child.as_path(), "4096", "2048"),
        ] {
            std::fs::write(dir.join("memory.max"), limit).unwrap();
            std::fs::write(dir.join("memory.current"), used).unwrap();
        }
        assert_eq!(cgroup_headroom(tmp.path(), Path::new("child")), Some(512));
        std::fs::write(child.join("memory.current"), "9000").unwrap();
        assert_eq!(cgroup_headroom(tmp.path(), Path::new("child")), Some(0));
        assert_eq!(cgroup_headroom(tmp.path(), Path::new("missing")), None);
    }

    #[test]
    fn windows_memory_observation_requires_two_valid_kib_values() {
        assert_eq!(
            windows_memory_info("16777216,9437184\r\n"),
            Some((16 * GIB, 9 * GIB))
        );
        assert_eq!(windows_memory_info("123,0"), Some((123 * 1024, 0)));
        for invalid in [
            "",
            "0,0",
            "0,1",
            "42,43",
            "1,2,3",
            "10,2\n10,2",
            "10,\n2",
            "-1,0",
            "+1,1",
            "100,N/A",
            "18446744073709551615,1",
        ] {
            assert_eq!(windows_memory_info(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn gpu_parser_rejects_ambiguous_and_invalid_observations() {
        let row = "0, NVIDIA RTX 4090, 24576, 20000, 8.9, 580.95.05, [N/A]";
        let devices = parse_gpus(row).unwrap();
        assert_eq!(devices[0].free_bytes, 20_000 * MIB);
        assert!(parse_gpus(&format!("{row}\n{row}")).is_none());
        assert!(parse_gpus("0, NVIDIA, 20, 21, 8.9, 580, Disabled").is_none());
        assert!(parse_gpus("0, NVIDIA, 24, N/A, 8.9, 580, Disabled").is_none());
        assert!(parse_gpus("corrupt").is_none());
    }

    #[test]
    fn recommendations_fail_closed_and_do_not_claim_placement() {
        let mut hw = Hardware {
            os: "linux",
            architecture: "x86_64",
            logical_cpus: Some(8),
            inference_build: true,
            cpu_preflight: Some(true),
            gpu_offload_supported: Some(true),
            memory_total_bytes: Some(8 * GIB),
            memory_available_bytes: Some(4 * GIB),
            cgroup_headroom_bytes: None,
            cgroup_memory_observation: "not measured",
            gpu_observation: "observed",
            gpu_visibility_filtered: false,
            gpus: parse_gpus("0, NVIDIA RTX 4090, 24576, 20000, 8.9, 580.95.05, [N/A]").unwrap(),
        };
        let profile = PROFILES[0];
        assert_eq!(recommend(&hw, profile).compute, Compute::GpuEstimate);
        hw.gpu_visibility_filtered = true;
        assert_eq!(recommend(&hw, profile).compute, Compute::Cpu);
        hw.gpu_visibility_filtered = false;
        hw.gpus[0].mig_mode = "Enabled".into();
        assert_eq!(recommend(&hw, profile).compute, Compute::Cpu);
        hw.gpus[0].mig_mode = "[N/A]".into();
        hw.gpu_offload_supported = None;
        assert_eq!(recommend(&hw, profile).compute, Compute::Cpu);
        hw.memory_available_bytes = None;
        assert_eq!(recommend(&hw, profile).compute, Compute::None);
        hw.memory_available_bytes = Some(8 * GIB);
        hw.inference_build = false;
        assert_eq!(recommend(&hw, profile).compute, Compute::None);
    }
}

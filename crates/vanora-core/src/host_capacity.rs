//! Read the operating system's view of available build resources.

use std::{
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use vanora_protocol::host_capacity::{HostCapacity, HostGpu};

/// Sample the host and the filesystem that contains the selected workspace.
pub async fn sample(workspace: &Path) -> HostCapacity {
    let workspace = workspace.to_owned();
    let resources = tokio::task::spawn_blocking(move || {
        (platform::hardware(), fs2::available_space(workspace).ok())
    });
    let start = platform::cpu_times();
    if start.is_some() {
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let cpu_busy_percent = start
        .zip(platform::cpu_times())
        .and_then(|(start, end)| busy_percent(start, end));
    let (hardware, available_disk_bytes) = resources.await.unwrap_or_default();
    HostCapacity {
        sampled_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64),
        operating_system: std::env::consts::OS.to_owned(),
        architecture: std::env::consts::ARCH.to_owned(),
        cpu_model: hardware.cpu_model,
        logical_cores: std::thread::available_parallelism().ok().map(usize::from),
        physical_cores: hardware.physical_cores,
        total_memory_bytes: hardware.total_memory,
        available_memory_bytes: hardware.available_memory,
        cpu_busy_percent,
        available_disk_bytes,
        gpus: hardware.gpus,
        file_only_host_tasks: crate::session::HOST_TASK_FILE_TOOLS_ONLY,
        tasks: None,
        recent_tasks: Vec::new(),
    }
}

#[derive(Default)]
struct Hardware {
    cpu_model: Option<String>,
    physical_cores: Option<usize>,
    total_memory: Option<u64>,
    available_memory: Option<u64>,
    gpus: Option<Vec<HostGpu>>,
}

fn busy_percent((start, start_idle): (u64, u64), (end, end_idle): (u64, u64)) -> Option<u8> {
    let total = end.checked_sub(start)?;
    let idle = end_idle.checked_sub(start_idle)?;
    let busy = total.checked_sub(idle)?;
    (100 * u128::from(busy))
        .checked_div(u128::from(total))
        .and_then(|percent| percent.try_into().ok())
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::{collections::HashSet, fs};

    pub(super) fn cpu_times() -> Option<(u64, u64)> {
        let stat = fs::read_to_string("/proc/stat").ok()?;
        let mut fields = stat.lines().next()?.split_whitespace();
        if fields.next()? != "cpu" {
            return None;
        }
        // guest and guest_nice are already included in user and nice.
        let ticks: Vec<u64> = fields
            .take(8)
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        let idle = ticks.get(3)? + ticks.get(4).copied().unwrap_or_default();
        Some((ticks.iter().sum(), idle))
    }

    pub(super) fn hardware() -> Hardware {
        let cpu = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        let field = |record: &str, name: &str| {
            record.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key.trim() == name).then(|| value.trim().to_owned())
            })
        };
        let model = field(&cpu, "model name")
            .or_else(|| field(&cpu, "Hardware"))
            .or_else(|| field(&cpu, "Processor"));
        let cores: HashSet<_> = cpu
            .split("\n\n")
            .filter_map(|record| Some((field(record, "physical id")?, field(record, "core id")?)))
            .collect();
        let memory = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let memory_bytes = |key| {
            field(&memory, key)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        };
        Hardware {
            cpu_model: model,
            physical_cores: (!cores.is_empty()).then_some(cores.len()),
            total_memory: memory_bytes("MemTotal"),
            available_memory: memory_bytes("MemAvailable"),
            gpus: gpus(),
        }
    }

    fn gpus() -> Option<Vec<HostGpu>> {
        let mut devices = Vec::new();
        let mut unidentified = false;
        for entry in fs::read_dir("/sys/class/drm").ok()?.flatten() {
            let Some(index) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix("card")?.parse::<u32>().ok())
            else {
                continue;
            };
            let device = entry.path().join("device");
            let read = |name| {
                fs::read_to_string(device.join(name))
                    .ok()
                    .map(|s| s.trim().to_owned())
            };
            let name = read("product_name")
                .or_else(|| Some(format!("PCI {}:{}", read("vendor")?, read("device")?)));
            if let Some(name) = name {
                devices.push((
                    index,
                    HostGpu {
                        name,
                        dedicated_memory_bytes: read("mem_info_vram_total")
                            .and_then(|s| s.parse().ok()),
                    },
                ));
            } else {
                unidentified = true;
            }
        }
        if devices.is_empty() && unidentified {
            return None;
        }
        devices.sort_by_key(|(index, _)| *index);
        Some(devices.into_iter().map(|(_, gpu)| gpu).collect())
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::{
            Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_QWORD, RRF_RT_REG_SZ, RegGetValueW},
            SystemInformation::{
                GetLogicalProcessorInformation, GlobalMemoryStatusEx, MEMORYSTATUSEX,
                RelationProcessorCore, SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
            },
            Threading::GetSystemTimes,
        },
    };

    pub(super) fn cpu_times() -> Option<(u64, u64)> {
        let (mut idle, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // The function fills three valid out-pointers on success.
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        let ticks =
            |time: FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
        (ok != 0).then(|| (ticks(kernel) + ticks(user), ticks(idle)))
    }

    pub(super) fn hardware() -> Hardware {
        let mut memory = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..MEMORYSTATUSEX::default()
        };
        // Windows requires the length field to be initialized before writing the result.
        let memory_ok = unsafe { GlobalMemoryStatusEx(&mut memory) } != 0;
        let cpu_model = reg_string(
            r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
            "ProcessorNameString",
        );
        let gpus: Vec<_> = (0..32)
            .filter_map(|index| {
                let key = format!(r"SYSTEM\CurrentControlSet\Control\Class\{{4d36e968-e325-11ce-bfc1-08002be10318}}\{index:04}");
                Some(HostGpu {
                    name: reg_string(&key, "DriverDesc")?,
                    dedicated_memory_bytes: registry_value::<8>(&key, "HardwareInformation.qwMemorySize", RRF_RT_REG_QWORD)
                        .map(|(bytes, _)| u64::from_ne_bytes(bytes)),
                })
            })
            .collect();
        Hardware {
            cpu_model,
            physical_cores: physical_cores(),
            total_memory: memory_ok.then_some(memory.ullTotalPhys),
            available_memory: memory_ok.then_some(memory.ullAvailPhys),
            gpus: (!gpus.is_empty()).then_some(gpus),
        }
    }

    fn physical_cores() -> Option<usize> {
        let mut bytes = 0;
        // The initial call obtains the necessary buffer size.
        unsafe { GetLogicalProcessorInformation(std::ptr::null_mut(), &mut bytes) };
        let entry_size = std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
        let mut entries = vec![
            SYSTEM_LOGICAL_PROCESSOR_INFORMATION::default();
            (bytes as usize).div_ceil(entry_size)
        ];
        if entries.is_empty() {
            return None;
        }
        // The typed buffer is aligned and large enough for the reported byte size.
        if unsafe { GetLogicalProcessorInformation(entries.as_mut_ptr(), &mut bytes) } == 0 {
            return None;
        }
        let count = entries
            .get(..bytes as usize / entry_size)?
            .iter()
            .filter(|entry| entry.Relationship == RelationProcessorCore)
            .count();
        (count != 0).then_some(count)
    }

    fn reg_string(key: &str, name: &str) -> Option<String> {
        let (bytes, length) = registry_value::<1024>(key, name, RRF_RT_REG_SZ)?;
        let words: Vec<_> = bytes[..length]
            .chunks_exact(2)
            .map(|pair| u16::from_ne_bytes([pair[0], pair[1]]))
            .take_while(|word| *word != 0)
            .collect();
        Some(String::from_utf16(&words).ok()?.trim().to_owned()).filter(|text| !text.is_empty())
    }

    fn registry_value<const SIZE: usize>(
        key: &str,
        name: &str,
        flags: u32,
    ) -> Option<([u8; SIZE], usize)> {
        let key: Vec<_> = key.encode_utf16().chain([0]).collect();
        let name: Vec<_> = name.encode_utf16().chain([0]).collect();
        let mut bytes = [0; SIZE];
        let mut length = SIZE as u32;
        // The names are terminated and the data buffer has the declared capacity.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                name.as_ptr(),
                flags,
                std::ptr::null_mut(),
                bytes.as_mut_ptr().cast(),
                &mut length,
            )
        };
        (status == 0 && length as usize <= SIZE).then_some((bytes, length as usize))
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    pub(super) fn cpu_times() -> Option<(u64, u64)> {
        None
    }

    pub(super) fn hardware() -> Hardware {
        let sysctl = |key| {
            let output = std::process::Command::new("/usr/sbin/sysctl")
                .args(["-n", key])
                .output()
                .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        };
        Hardware {
            cpu_model: sysctl("machdep.cpu.brand_string"),
            physical_cores: sysctl("hw.physicalcpu").and_then(|value| value.parse().ok()),
            total_memory: sysctl("hw.memsize").and_then(|value| value.parse().ok()),
            ..Hardware::default()
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    use super::*;

    pub(super) fn cpu_times() -> Option<(u64, u64)> {
        None
    }

    pub(super) fn hardware() -> Hardware {
        Hardware::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calculates_cpu_use_only_for_valid_counter_intervals() {
        assert_eq!(busy_percent((100, 50), (200, 75)), Some(75));
        assert_eq!(busy_percent((100, 50), (100, 50)), None);
        assert_eq!(busy_percent((100, 50), (105, 90)), None);
        assert_eq!(busy_percent((100, 50), (5, 1)), None);
    }
}

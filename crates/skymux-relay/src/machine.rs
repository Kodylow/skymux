//! How large the machine is that the relay runs on.

/// The memory that this program may use, going by its service or container or else the whole machine.
#[cfg(target_os = "linux")]
pub(crate) fn memory_of_machine() -> Option<usize> {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let groups = read("/proc/self/cgroup").unwrap_or_default();
    let limits = limit_files(&groups).into_iter().filter_map(|f| read(&f));
    let limits = limits.filter_map(|text| text.trim().parse().ok());
    limits
        .chain(read("/proc/meminfo").and_then(|text| total(&text)))
        .min()
}

/// Every file that may limit the memory of the groups in `/proc/self/cgroup`. A group's parents limit
/// it too. The top folder comes always, because a container may see its own group there under a path
/// that only exists outside.
#[cfg(target_os = "linux")]
fn limit_files(groups: &str) -> Vec<String> {
    let version_2 = ("/sys/fs/cgroup", "memory.max");
    let version_1 = ("/sys/fs/cgroup/memory", "memory.limit_in_bytes");
    let mut files = vec![];
    for (top, name) in [version_2, version_1] {
        files.push(format!("{top}/{name}"));
    }
    for line in groups.lines() {
        let mut parts = line.splitn(3, ':').skip(1);
        let (Some(kinds), Some(path)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (top, name) = match kinds {
            "" => version_2,
            kinds if kinds.split(',').any(|k| k == "memory") => version_1,
            _ => continue,
        };
        let mut path = path.trim_end_matches('/');
        while let Some((parent, _)) = path.rsplit_once('/') {
            files.push(format!("{top}{path}/{name}"));
            path = parent;
        }
    }
    files
}

#[cfg(target_os = "linux")]
fn total(meminfo: &str) -> Option<usize> {
    let line = meminfo.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
    let kib: usize = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1024)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn memory_of_machine() -> Option<usize> {
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn the_size_of_the_machine_is_read_from_the_system() {
        let meminfo = "MemTotal:        4030464 kB\nMemFree:          123 kB\n";
        assert_eq!(total(meminfo), Some(4_030_464 * 1024));
        assert_eq!(total("MemFree: 1 kB"), None);
        assert!(memory_of_machine().is_some());
    }

    #[test]
    fn the_limits_of_a_service_and_its_parents_count() {
        let systemd = limit_files("0::/system.slice/skymux-relay.service\n");
        for file in [
            "/sys/fs/cgroup/memory.max",
            "/sys/fs/cgroup/system.slice/memory.max",
            "/sys/fs/cgroup/system.slice/skymux-relay.service/memory.max",
        ] {
            assert!(systemd.iter().any(|f| f == file), "{file}");
        }
        let docker = limit_files("5:cpu:/a\n4:memory:/docker/ab\nnonsense\n0::/\n");
        let file = "/sys/fs/cgroup/memory/docker/ab/memory.limit_in_bytes";
        assert!(docker.iter().any(|f| f == file));
        assert_eq!(docker.len(), 4, "{docker:?}");
    }
}

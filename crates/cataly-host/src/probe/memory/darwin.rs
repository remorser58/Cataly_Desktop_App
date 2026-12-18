//! No helper process or polling thread. Query only at admission or on an
//! explicit Memory request. XNU's pressure sysctl returns dispatch flags,
//! not the internal (zero-based) vm_pressure_level enumeration.
use std::io::{self, ErrorKind};

#[cfg(target_os = "macos")]
pub(in crate::probe) fn available() -> io::Result<u64> {
    use sysctl::{Ctl, CtlValue, Sysctl};
    estimate(|name| {
        let value = Ctl::new(name)
            .and_then(|ctl| ctl.value())
            .map_err(io::Error::other)?;
        match value {
            CtlValue::Uint(n) | CtlValue::U32(n) => Ok(u64::from(n)),
            CtlValue::Int(n) | CtlValue::S32(n) if n >= 0 => Ok(n as u64),
            CtlValue::Ulong(n) | CtlValue::U64(n) => Ok(n),
            CtlValue::Long(n) | CtlValue::S64(n) if n >= 0 => Ok(n as u64),
            _ => Err(ErrorKind::InvalidData.into()),
        }
    })
}

fn estimate(mut read: impl FnMut(&str) -> io::Result<u64>) -> io::Result<u64> {
    // An admission estimate, not RSS or a guarantee. Count file-backed
    // pages once; never add speculative pages again or count pageable
    // anonymous memory that would need compression or swap.
    let page = read("hw.pagesize")?;
    if !matches!(page, 4096 | 16384) {
        return Err(ErrorKind::InvalidData.into());
    }
    let free = read("vm.page_free_count")?;
    let external = read("vm.page_pageable_external_count")?;
    match read("kern.memorystatus_vm_pressure_level")? {
        1 => free
            .checked_add(external)
            .and_then(|n| n.checked_mul(page))
            .ok_or_else(|| ErrorKind::InvalidData.into()),
        2 | 4 => Ok(0), // warning or critical: no new worker, even with reclaimable cache
        _ => Err(ErrorKind::InvalidData.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cataly_core::pressure::{HEADROOM, PER_STARTING, Sample};

    #[test]
    fn only_normal_pressure_and_known_page_sizes_allow_starts() {
        for page in [4096, 16384] {
            let budget = HEADROOM + 2 * PER_STARTING;
            let measured = |level| {
                estimate(|key| {
                    Ok(match key {
                        "hw.pagesize" => page,
                        "vm.page_free_count" => HEADROOM / page,
                        "vm.page_pageable_external_count" => 2 * PER_STARTING / page,
                        "kern.memorystatus_vm_pressure_level" => level,
                        other => panic!("unexpected counter: {other}"),
                    })
                })
            };
            let bytes = measured(1).unwrap();
            assert_eq!(bytes, budget);
            assert!(Sample::new(Some(bytes), 1).allows(true));
            assert!(!Sample::new(Some(bytes), 2).allows(true));
            for level in [2, 4] {
                assert_eq!(measured(level).unwrap(), 0);
            }
            for unknown in [0, 3, 8] {
                assert!(measured(unknown).is_err());
            }
        }
    }

    #[test]
    fn missing_or_inconsistent_counters_fail_closed() {
        for values in [
            &[4096, 2, 3][..],
            &[4096, 0],
            &[0],
            &[8192],
            &[],
            &[16384, u64::MAX, 1, 1],
            &[4096, u64::MAX, 0, 1],
        ] {
            let mut input = values.iter();
            assert!(
                estimate(|_| input
                    .next()
                    .copied()
                    .ok_or_else(|| ErrorKind::NotFound.into()))
                .is_err()
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_memory_sample_is_available() {
        let bytes = available().expect("Mac kernel memory counters must be readable");
        assert_eq!(bytes % 4096, 0);
    }
}

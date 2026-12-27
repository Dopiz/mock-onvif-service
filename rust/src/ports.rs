//! Thread-safe ONVIF port allocator.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::Mutex;

use crate::config::PORT_PROBE_TIMEOUT;
use crate::error::{Result, ServiceError};

/// Best-effort probe: is something already listening on this port?
fn port_in_use(port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&addr, PORT_PROBE_TIMEOUT).is_ok()
}

pub struct PortAllocator {
    min: u16,
    max: u16,
    used: Mutex<HashSet<u16>>,
    probe: fn(u16) -> bool,
}

impl PortAllocator {
    /// Allocates from `min..max` (upper bound exclusive).
    pub fn new(min: u16, max: u16) -> Self {
        Self::with_probe(min, max, port_in_use)
    }

    pub fn with_probe(min: u16, max: u16, probe: fn(u16) -> bool) -> Self {
        PortAllocator { min, max, used: Mutex::new(HashSet::new()), probe }
    }

    fn used(&self) -> std::sync::MutexGuard<'_, HashSet<u16>> {
        self.used.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn allocate(&self) -> Result<u16> {
        let mut used = self.used();
        for port in self.min..self.max {
            if used.contains(&port) {
                continue;
            }
            // Taken by something else: remember it so later scans skip it.
            let busy = (self.probe)(port);
            used.insert(port);
            if !busy {
                return Ok(port);
            }
        }
        Err(ServiceError::PortAllocation(format!(
            "No available ports in range {}-{}",
            self.min, self.max
        )))
    }

    /// Allocate `count` ports, preferring the first contiguous run so a batch
    /// of cameras gets consecutive ports. Falls back to scattered ports when
    /// the range is too fragmented.
    pub fn allocate_block(&self, count: usize) -> Result<Vec<u16>> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut used = self.used();
        let mut free: Vec<u16> = Vec::new();
        let mut run: Vec<u16> = Vec::new();
        for port in self.min..self.max {
            if used.contains(&port) {
                run.clear();
                continue;
            }
            if (self.probe)(port) {
                used.insert(port);
                run.clear();
                continue;
            }
            free.push(port);
            run.push(port);
            if run.len() == count {
                used.extend(run.iter().copied());
                return Ok(run);
            }
        }
        if free.len() >= count {
            free.truncate(count);
            used.extend(free.iter().copied());
            tracing::warn!(
                "No contiguous run of {count} ports in {}-{}; falling back to scattered allocation",
                self.min,
                self.max
            );
            return Ok(free);
        }
        Err(ServiceError::PortAllocation(format!(
            "Need {count} ports but only {} free in range {}-{}",
            free.len(),
            self.min,
            self.max
        )))
    }

    /// Reserve a specific port. Returns false when it is already taken.
    pub fn reserve(&self, port: u16) -> bool {
        let mut used = self.used();
        if used.contains(&port) || (self.probe)(port) {
            return false;
        }
        used.insert(port);
        true
    }

    pub fn release(&self, port: u16) {
        self.used().remove(&port);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn free(_: u16) -> bool {
        false
    }

    #[test]
    fn allocates_sequentially_and_reuses_released() {
        let a = PortAllocator::with_probe(12000, 12010, free);
        assert_eq!(a.allocate().unwrap(), 12000);
        assert_eq!(a.allocate().unwrap(), 12001);
        a.release(12000);
        assert_eq!(a.allocate().unwrap(), 12000);
    }

    #[test]
    fn exhaustion_is_a_503() {
        let a = PortAllocator::with_probe(12000, 12002, free);
        a.allocate().unwrap();
        a.allocate().unwrap();
        let err = a.allocate().unwrap_err();
        assert_eq!(err.http_status(), 503);
    }

    #[test]
    fn skips_ports_in_use_by_other_processes() {
        let a = PortAllocator::with_probe(12000, 12010, |p| p == 12000 || p == 12001);
        assert_eq!(a.allocate().unwrap(), 12002);
        assert!(!a.reserve(12001));
    }

    #[test]
    fn reserve_marks_port_used() {
        let a = PortAllocator::with_probe(12000, 12010, free);
        assert!(a.reserve(12000));
        assert!(!a.reserve(12000));
        assert_eq!(a.allocate().unwrap(), 12001);
    }

    #[test]
    fn block_is_contiguous() {
        let a = PortAllocator::with_probe(12000, 12020, free);
        assert_eq!(a.allocate_block(4).unwrap(), vec![12000, 12001, 12002, 12003]);
        assert_eq!(a.allocate_block(0).unwrap(), Vec::<u16>::new());
    }

    #[test]
    fn block_skips_holes_too_small() {
        let a = PortAllocator::with_probe(12000, 12020, free);
        let first = a.allocate_block(6).unwrap();
        a.release(first[1]);
        a.release(first[2]); // hole of 2 at 12001-12002
        assert_eq!(a.allocate_block(3).unwrap(), vec![12006, 12007, 12008]);
        assert_eq!(a.allocate_block(2).unwrap(), vec![12001, 12002]);
    }

    #[test]
    fn block_falls_back_to_scattered() {
        let a = PortAllocator::with_probe(12000, 12006, free);
        for p in [12001, 12003, 12005] {
            assert!(a.reserve(p));
        }
        assert_eq!(a.allocate_block(3).unwrap(), vec![12000, 12002, 12004]);
    }

    #[test]
    fn block_fails_without_side_effects_when_too_few_free() {
        let a = PortAllocator::with_probe(12000, 12004, free);
        a.reserve(12000);
        assert!(a.allocate_block(4).is_err());
        assert_eq!(a.allocate_block(3).unwrap(), vec![12001, 12002, 12003]);
    }

    #[test]
    fn real_probe_detects_listener() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(port_in_use(port));
        drop(listener);
        assert!(!port_in_use(port));
    }
}

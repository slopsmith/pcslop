//! Finds the device behind an I/O port or a memory address.

use crate::device::{Claim, Claims};

const PORTS: usize = 1 << 16;

pub(crate) struct AddressMap {
    claims: Claims,
    /// For each port, 1 + the index in `claims.ports`, or 0 where nothing decodes.
    ports: Box<[u16]>,
}

impl AddressMap {
    pub fn new() -> AddressMap {
        AddressMap { claims: Claims::default(), ports: vec![0; PORTS].into_boxed_slice() }
    }

    /// Takes over new claims. Movable ranges win over fixed ones, and later
    /// devices over earlier ones.
    pub fn update(&mut self, mut claims: Claims) {
        claims.ports.sort_by_key(|c| c.movable);
        if claims == self.claims {
            return;
        }
        self.ports.fill(0);
        for (i, c) in claims.ports.iter().enumerate() {
            let start = c.base as usize;
            let end = (start + c.len as usize).min(PORTS);
            self.ports[start..end].fill(i as u16 + 1);
        }
        self.claims = claims;
    }

    #[inline]
    pub fn port(&self, port: u16) -> Option<Claim> {
        let i = self.ports[port as usize].checked_sub(1)?;
        Some(self.claims.ports[i as usize])
    }

    #[inline]
    pub fn mem(&self, addr: u32) -> Option<Claim> {
        self.claims.mem.iter().find(|c| addr.wrapping_sub(c.base) < c.len).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(dev: u16, f: impl FnOnce(&mut Claims)) -> Claims {
        let mut c = Claims { dev, ..Claims::default() };
        f(&mut c);
        c
    }

    #[test]
    fn a_port_leads_to_the_device_that_claims_it() {
        let mut m = AddressMap::new();
        m.update(claims(3, |c| c.ports(7, 0x60..0x61)));
        assert_eq!(m.port(0x60).map(|c| (c.dev, c.region)), Some((3, 7)));
        assert_eq!(m.port(0x61), None);
    }

    #[test]
    fn a_range_that_moved_no_longer_answers_at_its_old_base() {
        let mut m = AddressMap::new();
        m.update(claims(1, |c| c.movable_ports(0, Some(0xc000), 0x20)));
        m.update(claims(1, |c| c.movable_ports(0, Some(0xd000), 0x20)));
        assert_eq!(m.port(0xc000), None);
        assert_eq!(m.port(0xd01f).map(|c| c.base), Some(0xd000));
    }

    #[test]
    fn a_range_at_the_top_of_port_space_is_cut_off_there() {
        let mut m = AddressMap::new();
        m.update(claims(1, |c| c.movable_ports(0, Some(0xffc0), 0x100)));
        assert!(m.port(0xffff).is_some());
        assert_eq!(m.port(0), None);
    }

    #[test]
    fn memory_ranges_end_before_their_length() {
        let mut m = AddressMap::new();
        m.update(claims(2, |c| c.mem(0, 0xfed0_0000, 0x400)));
        assert!(m.mem(0xfed0_03ff).is_some());
        assert_eq!(m.mem(0xfed0_0400), None);
    }
}

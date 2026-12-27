//! Counts how often untranslated blocks were reached, so that the interpreter
//! runs those that come up only a few times.

const SLOTS: usize = 1 << 18;

/// A count for each block key, in a table of fixed size: a key that lands on
/// another's slot takes it over half of the time. At random, or blocks of one
/// loop that share a slot would stay cold forever.
pub struct Heat {
    /// The key's upper hash bits, then the count in the low 8 bits.
    slots: Vec<u32>,
    random: u32,
}

impl Heat {
    pub fn new() -> Heat {
        Heat { slots: vec![0; SLOTS], random: 1 }
    }

    fn slot(key: u64) -> (usize, u32) {
        let h = key.wrapping_mul(crate::runtime::HASH_MUL);
        ((h >> 46) as usize, (h >> 14) as u32 & !0xff)
    }

    /// Counts one more visit to `key` and returns how many there were.
    pub fn visit(&mut self, key: u64) -> u8 {
        let (at, tag) = Self::slot(key);
        let s = &mut self.slots[at];
        if *s & !0xff == tag {
            let n = (*s as u8).saturating_add(1);
            *s = tag | n as u32;
            return n;
        }
        self.random = self.random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        if *s == 0 || self.random >> 31 != 0 {
            *s = tag | 1;
        }
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_that_share_a_slot_all_get_warm() {
        let at = Heat::slot(1).0;
        let mut cold: Vec<u64> = (1..).filter(|&k| Heat::slot(k).0 == at).take(4).collect();
        let mut heat = Heat::new();
        for _ in 0..100 {
            cold.retain(|&k| heat.visit(k) < 2);
        }
        assert!(cold.is_empty());
    }
}

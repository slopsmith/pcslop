//! High Precision Event Timer (IA-PC HPET specification 1.0a), laid out like
//! the ICH7's: three timers, timer 0 64-bit and periodic, timers 1 and 2
//! 32-bit one-shot, with legacy replacement routing. Comparator writes in
//! periodic mode follow QEMU's `hw/timer/hpet.c` (Beth Kon, the QEMU authors).

pub const BASE: u32 = 0xfed0_0000;
pub const SIZE: u32 = 0x400;
pub const FREQ_HZ: u64 = 14_318_180;
const PERIOD_FS: u64 = 69_841_279;
const TIMERS: usize = 3;

mod reg {
    pub const CAP: u32 = 0x000;
    pub const CONFIG: u32 = 0x010;
    pub const STATUS: u32 = 0x020;
    pub const COUNTER: u32 = 0x0f0;
    pub const TIMER0: u32 = 0x100;
    pub const TIMER_STRIDE: u32 = 0x20;
}

mod config {
    pub const ENABLE: u64 = 1 << 0;
    pub const LEGACY: u64 = 1 << 1;
}

pub mod timer {
    pub const LEVEL: u64 = 1 << 1;
    pub const INT_ENABLE: u64 = 1 << 2;
    pub const PERIODIC: u64 = 1 << 3;
    pub const PERIODIC_CAP: u64 = 1 << 4;
    pub const SIZE_64: u64 = 1 << 5;
    pub const SET_VALUE: u64 = 1 << 6;
    pub const MODE_32: u64 = 1 << 8;
    pub const ROUTE_SHIFT: u32 = 9;
    pub const ROUTE: u64 = 0x1f << ROUTE_SHIFT;
}

/// Where a timer's interrupt goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Route {
    /// An ISA IRQ, which reaches both 8259s and the I/O APIC.
    Isa(u8),
    /// An I/O APIC input above the ISA range.
    Gsi(u8),
}

fn ticks_at(ns: u64) -> u64 {
    (ns as u128 * FREQ_HZ as u128 / 1_000_000_000) as u64
}

fn ns_at(ticks: u64) -> u64 {
    (ticks as u128 * 1_000_000_000).div_ceil(FREQ_HZ as u128) as u64
}

#[derive(Clone, Copy, Default, snapshot::Snap)]
struct Timer {
    config: u64,
    comparator: u64,
    period: u64,
    /// Counter value up to which this timer has been checked for a match.
    checked: u64,
}

#[derive(Clone, snapshot::Snap)]
pub struct Hpet {
    config: u64,
    status: u64,
    /// The main counter when it last stopped, or when `started` was taken.
    counter: u64,
    /// Board time at which the counter began running from `counter`.
    started: Option<u64>,
    timers: [Timer; TIMERS],
}

impl Default for Hpet {
    fn default() -> Self {
        let mut timers = [Timer::default(); TIMERS];
        for t in &mut timers {
            t.comparator = u64::MAX;
        }
        Hpet { config: 0, status: 0, counter: 0, started: None, timers }
    }
}

impl Hpet {
    fn caps(t: usize) -> u64 {
        let routes: u64 = if t == 2 { 1 << 11 | 0xf << 20 } else { 0xf << 20 };
        let size = if t == 0 { timer::PERIODIC_CAP | timer::SIZE_64 } else { 0 };
        routes << 32 | size
    }

    fn writable(t: usize) -> u64 {
        let base = timer::LEVEL | timer::INT_ENABLE | timer::SET_VALUE | timer::ROUTE;
        if t == 0 { base | timer::PERIODIC | timer::MODE_32 } else { base }
    }

    fn mask(&self, t: usize) -> u64 {
        let c = self.timers[t].config;
        if Self::caps(t) & timer::SIZE_64 != 0 && c & timer::MODE_32 == 0 { u64::MAX } else { u32::MAX as u64 }
    }

    pub fn counter(&self, now: u64) -> u64 {
        match self.started {
            Some(s) => self.counter.wrapping_add(ticks_at(now.saturating_sub(s))),
            None => self.counter,
        }
    }

    /// True while legacy replacement routing takes over ISA IRQs 0 and 8.
    pub fn legacy(&self) -> bool {
        self.config & (config::ENABLE | config::LEGACY) == config::ENABLE | config::LEGACY
    }

    pub fn route(&self, t: usize) -> Route {
        if self.legacy() && t < 2 {
            return Route::Isa(if t == 0 { 0 } else { 8 });
        }
        let r = ((self.timers[t].config & timer::ROUTE) >> timer::ROUTE_SHIFT) as u8;
        if r < 16 { Route::Isa(r) } else { Route::Gsi(r) }
    }

    pub fn level_triggered(&self, t: usize) -> bool {
        self.timers[t].config & timer::LEVEL != 0
    }

    /// The level of a level-triggered timer's interrupt line.
    pub fn line(&self, t: usize) -> bool {
        self.level_triggered(t) && self.status & 1 << t != 0
    }

    fn reg64(&self, off: u32, now: u64) -> u64 {
        match off {
            reg::CAP => 1 | ((TIMERS as u64 - 1) << 8) | 1 << 13 | 1 << 15 | 0x8086 << 16 | PERIOD_FS << 32,
            reg::CONFIG => self.config,
            reg::STATUS => self.status,
            reg::COUNTER => self.counter(now),
            o if (reg::TIMER0..reg::TIMER0 + TIMERS as u32 * reg::TIMER_STRIDE).contains(&o) => {
                let t = ((o - reg::TIMER0) / reg::TIMER_STRIDE) as usize;
                match (o - reg::TIMER0) % reg::TIMER_STRIDE {
                    0 => Self::caps(t) | self.timers[t].config,
                    8 => self.timers[t].comparator & self.mask(t),
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    pub fn read(&self, off: u32, size: u8, now: u64) -> u32 {
        let v = self.reg64(off & !7, now) >> (8 * (off & 7));
        (v as u32) & (u32::MAX >> (32 - 8 * size as u32))
    }

    pub fn write(&mut self, off: u32, size: u8, v: u32, now: u64) {
        let shift = 8 * (off & 7);
        let bits = (u32::MAX >> (32 - 8 * size as u32)) as u64;
        let mask = bits << shift;
        let value = (v as u64 & bits) << shift;
        let merge = |old: u64| old & !mask | value;
        match off & !7 {
            reg::CONFIG => {
                let old = self.config;
                self.config = merge(old) & (config::ENABLE | config::LEGACY);
                if (old ^ self.config) & config::ENABLE != 0 {
                    if self.config & config::ENABLE != 0 {
                        self.started = Some(now);
                        for t in &mut self.timers {
                            t.checked = self.counter;
                        }
                    } else {
                        self.counter = self.counter(now);
                        self.started = None;
                    }
                }
            }
            reg::STATUS => self.status &= !value,
            reg::COUNTER if self.started.is_none() => {
                self.counter = merge(self.counter);
                for t in &mut self.timers {
                    t.checked = self.counter;
                }
            }
            o if (reg::TIMER0..reg::TIMER0 + TIMERS as u32 * reg::TIMER_STRIDE).contains(&o) => {
                let t = ((o - reg::TIMER0) / reg::TIMER_STRIDE) as usize;
                match (o - reg::TIMER0) % reg::TIMER_STRIDE {
                    0 => self.write_timer_config(t, merge(self.timers[t].config)),
                    8 => self.write_comparator(t, merge(self.timers[t].comparator), now),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn write_timer_config(&mut self, t: usize, v: u64) {
        let w = Self::writable(t);
        let mut c = self.timers[t].config & !w | v & w;
        let route = (c & timer::ROUTE) >> timer::ROUTE_SHIFT;
        if Self::caps(t) >> 32 & 1 << route == 0 {
            c = c & !timer::ROUTE | self.timers[t].config & timer::ROUTE;
        }
        self.timers[t].config = c;
        if c & timer::LEVEL == 0 {
            self.status &= !(1 << t);
        }
    }

    fn write_comparator(&mut self, t: usize, v: u64, now: u64) {
        let mask = self.mask(t);
        let counter = self.counter(now);
        let tm = &mut self.timers[t];
        let v = v & mask;
        if tm.config & timer::PERIODIC == 0 || tm.config & timer::SET_VALUE != 0 {
            tm.comparator = v;
        }
        tm.period = v;
        tm.config &= !timer::SET_VALUE;
        tm.checked = counter;
    }

    /// Advances the timers to `now` and returns a bit for each timer whose
    /// comparator the counter reached with its interrupt enabled.
    pub fn poll(&mut self, now: u64) -> u8 {
        if self.started.is_none() {
            return 0;
        }
        let counter = self.counter(now);
        let mut fired = 0;
        for i in 0..TIMERS {
            let mask = self.mask(i);
            let t = &mut self.timers[i];
            let due = t.comparator.wrapping_sub(t.checked) & mask;
            let elapsed = counter.wrapping_sub(t.checked) & mask;
            t.checked = counter;
            if due == 0 || due > elapsed {
                continue;
            }
            if t.config & timer::PERIODIC != 0 && t.period & mask != 0 {
                let late = counter.wrapping_sub(t.comparator) & mask;
                let steps = late / t.period + 1;
                t.comparator = t.comparator.wrapping_add(steps.wrapping_mul(t.period)) & mask;
            }
            if t.config & timer::INT_ENABLE != 0 {
                fired |= 1 << i;
                if t.config & timer::LEVEL != 0 {
                    self.status |= 1 << i;
                }
            }
        }
        fired
    }

    /// Nanoseconds until the next comparator match of a timer with its interrupt enabled.
    pub fn next_event_ns(&self, now: u64) -> Option<u64> {
        self.started?;
        let counter = self.counter(now);
        (0..TIMERS)
            .filter(|&i| self.timers[i].config & timer::INT_ENABLE != 0)
            .map(|i| {
                let d = self.timers[i].comparator.wrapping_sub(counter) & self.mask(i);
                ns_at(d.max(1))
            })
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    fn rd64(h: &Hpet, off: u32, now: u64) -> u64 {
        h.read(off, 4, now) as u64 | (h.read(off + 4, 4, now) as u64) << 32
    }

    fn wr64(h: &mut Hpet, off: u32, v: u64, now: u64) {
        h.write(off, 4, v as u32, now);
        h.write(off + 4, 4, (v >> 32) as u32, now);
    }

    fn enabled() -> Hpet {
        let mut h = Hpet::default();
        h.write(reg::CONFIG, 4, config::ENABLE as u32, 0);
        h
    }

    fn timer_reg(t: u32, r: u32) -> u32 {
        reg::TIMER0 + t * reg::TIMER_STRIDE + r
    }

    #[test]
    fn capabilities_satisfy_mac_os_x_apple_hpet() {
        let cap = rd64(&Hpet::default(), reg::CAP, 0);
        assert_eq!(cap & 0xff, 1, "revision");
        assert_ne!(cap & 1 << 15, 0, "legacy replacement capable");
        assert_eq!((cap >> 16) & 0xffff, 0x8086);
        assert_eq!((cap >> 8) & 0x1f, 2, "three timers");
        assert_eq!(cap >> 32, 69_841_279, "period of a 14.318 MHz clock in femtoseconds");
    }

    #[test]
    fn counter_holds_still_until_enabled() {
        let mut h = Hpet::default();
        assert_eq!(rd64(&h, reg::COUNTER, 10 * MS), 0);
        h.write(reg::CONFIG, 4, 1, 10 * MS);
        assert_eq!(rd64(&h, reg::COUNTER, 11 * MS), FREQ_HZ / 1000);
    }

    #[test]
    fn counter_keeps_its_value_across_a_stop() {
        let mut h = enabled();
        h.write(reg::CONFIG, 4, 0, MS);
        assert_eq!(rd64(&h, reg::COUNTER, 50 * MS), ticks_at(MS));
    }

    #[test]
    fn counter_can_be_set_only_while_stopped() {
        let mut h = Hpet::default();
        wr64(&mut h, reg::COUNTER, 1234, 0);
        assert_eq!(rd64(&h, reg::COUNTER, 0), 1234);
        h.write(reg::CONFIG, 4, 1, 0);
        wr64(&mut h, reg::COUNTER, 0, 0);
        assert_eq!(rd64(&h, reg::COUNTER, 0), 1234);
    }

    #[test]
    fn one_shot_timer_fires_once_at_its_comparator() {
        let mut h = enabled();
        h.write(timer_reg(0, 0), 4, timer::INT_ENABLE as u32, 0);
        wr64(&mut h, timer_reg(0, 8), ticks_at(5 * MS), 0);
        assert_eq!(h.poll(4 * MS), 0);
        assert_eq!(h.poll(5 * MS), 1);
        assert_eq!(h.poll(100 * MS), 0);
    }

    #[test]
    fn next_event_points_at_the_comparator() {
        let mut h = enabled();
        h.write(timer_reg(1, 0), 4, timer::INT_ENABLE as u32, 0);
        h.write(timer_reg(1, 8), 4, ticks_at(3 * MS) as u32, 0);
        let ns = h.next_event_ns(MS).unwrap();
        assert!(ns.abs_diff(2 * MS) < 100);
        assert_eq!(h.poll(MS + ns), 0b10);
    }

    #[test]
    fn disabled_interrupt_does_not_fire() {
        let mut h = enabled();
        wr64(&mut h, timer_reg(0, 8), 10, 0);
        assert_eq!(h.poll(MS), 0);
        assert_eq!(h.next_event_ns(0), None);
    }

    #[test]
    fn periodic_timer_fires_every_period_like_linux_programs_it() {
        let mut h = enabled();
        let period = ticks_at(MS) as u32;
        h.write(timer_reg(0, 0), 4, (timer::INT_ENABLE | timer::PERIODIC | timer::SET_VALUE | timer::MODE_32) as u32, 0);
        h.write(timer_reg(0, 8), 4, period, 0);
        h.write(timer_reg(0, 8), 4, period, 0);
        let fires = (1..=10).filter(|i| h.poll(i * MS) != 0).count();
        assert_eq!(fires, 10);
    }

    #[test]
    fn late_periodic_poll_fires_once_and_catches_up() {
        let mut h = enabled();
        h.write(timer_reg(0, 0), 4, (timer::INT_ENABLE | timer::PERIODIC | timer::SET_VALUE | timer::MODE_32) as u32, 0);
        h.write(timer_reg(0, 8), 4, ticks_at(MS) as u32, 0);
        h.write(timer_reg(0, 8), 4, ticks_at(MS) as u32, 0);
        assert_eq!(h.poll(10 * MS + 1), 1);
        assert!(h.next_event_ns(10 * MS + 1).unwrap() <= MS);
    }

    #[test]
    fn only_timer_zero_can_be_periodic_or_64_bit() {
        let mut h = Hpet::default();
        h.write(timer_reg(1, 0), 4, (timer::PERIODIC | timer::INT_ENABLE) as u32, 0);
        let c = rd64(&h, timer_reg(1, 0), 0);
        assert_eq!(c & (timer::PERIODIC | timer::SIZE_64 | timer::PERIODIC_CAP), 0);
        wr64(&mut h, timer_reg(1, 8), u64::MAX, 0);
        assert_eq!(rd64(&h, timer_reg(1, 8), 0), u32::MAX as u64);
    }

    #[test]
    fn thirty_two_bit_timer_matches_after_the_counter_wraps() {
        let mut h = Hpet::default();
        wr64(&mut h, reg::COUNTER, 0xffff_ff00, 0);
        h.write(reg::CONFIG, 4, 1, 0);
        h.write(timer_reg(1, 0), 4, timer::INT_ENABLE as u32, 0);
        h.write(timer_reg(1, 8), 4, 0x10, 0);
        assert_eq!(h.poll(ns_at(0x100 + 0x10)), 0b10);
    }

    #[test]
    fn legacy_replacement_routes_timers_zero_and_one_to_irq_0_and_8() {
        let mut h = Hpet::default();
        h.write(reg::CONFIG, 4, (config::ENABLE | config::LEGACY) as u32, 0);
        assert!(h.legacy());
        assert_eq!((h.route(0), h.route(1)), (Route::Isa(0), Route::Isa(8)));
    }

    #[test]
    fn legacy_routing_needs_the_counter_running() {
        let mut h = Hpet::default();
        h.write(reg::CONFIG, 4, config::LEGACY as u32, 0);
        assert!(!h.legacy());
    }

    #[test]
    fn route_outside_the_capability_is_ignored() {
        let mut h = Hpet::default();
        h.write(timer_reg(0, 0), 4, (21 << timer::ROUTE_SHIFT) as u32, 0);
        assert_eq!(h.route(0), Route::Gsi(21));
        h.write(timer_reg(0, 0), 4, (5 << timer::ROUTE_SHIFT) as u32, 0);
        assert_eq!(h.route(0), Route::Gsi(21));
        h.write(timer_reg(2, 0), 4, (11 << timer::ROUTE_SHIFT) as u32, 0);
        assert_eq!(h.route(2), Route::Isa(11));
    }

    #[test]
    fn level_triggered_timer_holds_its_line_until_status_is_cleared() {
        let mut h = enabled();
        h.write(timer_reg(2, 0), 4, (timer::INT_ENABLE | timer::LEVEL) as u32, 0);
        h.write(timer_reg(2, 8), 4, 100, 0);
        h.poll(MS);
        assert!(h.line(2));
        assert_eq!(h.read(reg::STATUS, 4, MS), 0b100);
        h.write(reg::STATUS, 4, 0b100, MS);
        assert!(!h.line(2));
    }

    #[test]
    fn edge_triggered_timer_sets_no_status() {
        let mut h = enabled();
        h.write(timer_reg(0, 0), 4, timer::INT_ENABLE as u32, 0);
        wr64(&mut h, timer_reg(0, 8), 100, 0);
        assert_eq!(h.poll(MS), 1);
        assert_eq!(h.read(reg::STATUS, 4, MS), 0);
    }

    #[test]
    fn byte_reads_see_the_right_part_of_a_register() {
        let h = Hpet::default();
        assert_eq!(h.read(reg::CAP + 2, 2, 0), 0x8086);
        assert_eq!(h.read(reg::CAP, 1, 0), 1);
    }
}

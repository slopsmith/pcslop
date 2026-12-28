//! MC146818-compatible RTC and CMOS RAM (Motorola MC146818A datasheet).
//! Time comes from the host clock. The periodic, alarm and update-ended
//! interrupts are implemented.
//!
//! Windows' APIC HALs keep their clock by counting periodic interrupts, so
//! periods that pass while the emulation thread is busy are remembered and
//! delivered one per read of register C, as QEMU's mc146818rtc does with its
//! "slew" lost tick policy (hw/rtc/mc146818rtc.c, the QEMU project authors).

use std::time::{SystemTime, UNIX_EPOCH};

pub const REG_A: usize = 0x0a;
pub const REG_B: usize = 0x0b;
pub const REG_C: usize = 0x0c;
pub const REG_D: usize = 0x0d;

const B_24H: u8 = 0x02;
const B_BINARY: u8 = 0x04;
const B_UIE: u8 = 0x10;
const B_AIE: u8 = 0x20;
const B_PIE: u8 = 0x40;
const B_SET: u8 = 0x80;
const C_UF: u8 = 0x10;
const C_AF: u8 = 0x20;
const C_PF: u8 = 0x40;
const C_IRQF: u8 = 0x80;
const CENTURY: usize = 0x32;
/// The IBM PS/2 century byte, which the non-ACPI Windows HAL reads.
const CENTURY_PS2: usize = 0x37;
const CENTURY_MCPX: usize = 0x7f;

/// Which RTC a board has.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    /// 128 bytes that the emulator fills in at each start, with the century
    /// at 0x37 as well, where the PS/2 had it.
    #[default]
    Virtual,
    /// An ICH's: 256 battery-backed bytes that belong to the board's firmware.
    Ich,
    /// The Xbox's: one index reaches all 256 bytes, and the time is in UTC.
    Mcpx,
}

/// An ICH answers at 0x74 to 0x77 as at 0x70 to 0x73, and here lets the index be read.
const INDEX_ALIAS: u16 = 0x74;
const UPPER_INDEX: u16 = 0x72;
const UPPER_DATA: u16 = 0x73;

/// `PCSLOP_CMOS_TRACE` logs every CMOS access, to follow what a board's firmware keeps there.
fn trace(what: &str, index: u8, v: u8) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("PCSLOP_CMOS_TRACE").is_some_and(|v| !v.is_empty())) {
        eprintln!("cmos: {what} {index:02x} {v:02x}");
    }
}

#[derive(snapshot::Snap)]
pub struct Rtc {
    pub ram: [u8; 128],
    index: u8,
    /// Bit 7 of the index port, which masks NMIs. We raise none.
    nmi_off: u8,
    /// Seconds added to the host clock by guest writes to the time registers.
    offset: i64,
    next_periodic_ns: u64,
    /// Periodic interrupts that came due and are not delivered yet.
    #[snap(skip)]
    missed_periodic: u32,
    /// The RTC second the update and alarm checks last saw.
    last_second: Option<i64>,
    #[snap(skip)]
    kind: Kind,
    upper: [u8; 128],
    upper_index: u8,
}

/// Periodic interrupts remembered for catch-up; beyond this, time is lost.
const MAX_MISSED: u64 = 1000;

impl Default for Rtc {
    fn default() -> Self {
        let mut ram = [0; 128];
        ram[REG_A] = 0x26;
        ram[REG_B] = B_24H;
        ram[REG_D] = 0x80;
        Rtc { ram, index: 0, nmi_off: 0, offset: 0, next_periodic_ns: 0, missed_periodic: 0, last_second: None, kind: Kind::Virtual, upper: [0; 128], upper_index: 0 }
    }
}

/// Converts days since 1970-01-01 to (year, month, day); Howard Hinnant's
/// `civil_from_days` (<https://howardhinnant.github.io/date_algorithms.html>).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[repr(C)]
struct Tm {
    fields: [i32; 9],
    gmtoff: std::ffi::c_long,
    zone: *const std::ffi::c_char,
}

unsafe extern "C" {
    fn localtime_r(time: *const i64, out: *mut Tm) -> *mut Tm;
}

/// Seconds east of UTC for the host's time zone at `utc`.
fn local_offset(utc: i64) -> i64 {
    let mut tm = Tm { fields: [0; 9], gmtoff: 0, zone: std::ptr::null() };
    if unsafe { localtime_r(&utc, &mut tm) }.is_null() {
        return 0;
    }
    tm.gmtoff as i64
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parses `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM` or `YYYY-MM-DDTHH:MM:SS` (a space
/// may stand in for the `T`) into seconds since 1970, read as local time.
pub fn parse_date(s: &str) -> Result<i64, String> {
    let bad = || format!("expected YYYY-MM-DD[THH:MM[:SS]], not {s:?}");
    let (date, time) = match s.split_once(['T', ' ']) {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let num = |v: &str, max: u32| v.parse::<u32>().ok().filter(|&n| n <= max).ok_or_else(bad);
    let mut d = date.split('-');
    let (Some(y), Some(mo), Some(day), None) = (d.next(), d.next(), d.next(), d.next()) else {
        return Err(bad());
    };
    let (y, mo, day) = (num(y, 9999)?, num(mo, 12)?, num(day, 31)?);
    if y < 1900 || mo == 0 || day == 0 || civil_from_days(days_from_civil(y as i64, mo, day)) != (y as i64, mo, day) {
        return Err(format!("{date} is not a valid date from 1900 to 9999"));
    }
    let mut secs = 0;
    if let Some(time) = time {
        let parts: Vec<&str> = time.split(':').collect();
        if !(2..=3).contains(&parts.len()) {
            return Err(bad());
        }
        secs = num(parts[0], 23)? * 3600 + num(parts[1], 59)? * 60 + parts.get(2).map_or(Ok(0), |p| num(p, 59))?;
    }
    Ok(days_from_civil(y as i64, mo, day) * 86_400 + secs as i64)
}

impl Rtc {
    /// Host time in seconds since 1970 in the local time zone, since PC
    /// operating systems (Windows in particular) keep the RTC in local time.
    fn host_seconds(&self) -> i64 {
        let utc = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        if self.kind == Kind::Mcpx { utc } else { utc + local_offset(utc) }
    }

    fn century(&self) -> usize {
        if self.kind == Kind::Mcpx { CENTURY_MCPX } else { CENTURY }
    }

    /// Starts the clock at `local_seconds` (seconds since 1970 in local
    /// time, as [`parse_date`] gives) from now on, as if the guest had set it.
    pub fn set_base(&mut self, local_seconds: i64) {
        let base = if self.kind == Kind::Mcpx { local_seconds - local_offset(local_seconds) } else { local_seconds };
        self.offset = base - self.host_seconds();
        self.last_second = None;
    }

    fn enc(&self, v: u32) -> u8 {
        if self.ram[REG_B] & B_BINARY != 0 { v as u8 } else { (((v / 10) << 4) | (v % 10)) as u8 }
    }

    fn dec(&self, v: u8) -> u32 {
        if self.ram[REG_B] & B_BINARY != 0 { v as u32 } else { (v >> 4) as u32 * 10 + (v & 0xf) as u32 }
    }

    fn refresh_time(&mut self) {
        if self.ram[REG_B] & B_SET != 0 {
            return;
        }
        let t = self.host_seconds() + self.offset;
        let days = t.div_euclid(86_400);
        let secs = t.rem_euclid(86_400) as u32;
        let (y, mo, d) = civil_from_days(days);
        let hour = secs / 3600;
        self.ram[0x00] = self.enc(secs % 60);
        self.ram[0x02] = self.enc(secs / 60 % 60);
        self.ram[0x04] = if self.ram[REG_B] & B_24H != 0 {
            self.enc(hour)
        } else {
            let h12 = if hour.is_multiple_of(12) { 12 } else { hour % 12 };
            self.enc(h12) | if hour >= 12 { 0x80 } else { 0 }
        };
        self.ram[0x06] = self.enc(((days + 4).rem_euclid(7) + 1) as u32);
        self.ram[0x07] = self.enc(d);
        self.ram[0x08] = self.enc(mo);
        self.ram[0x09] = self.enc((y % 100) as u32);
        self.ram[self.century()] = self.enc((y / 100) as u32);
        if self.kind == Kind::Virtual {
            self.ram[CENTURY_PS2] = self.ram[CENTURY];
        }
    }

    fn commit_time(&mut self) {
        let hour_raw = self.ram[0x04];
        let hour = if self.ram[REG_B] & B_24H != 0 {
            self.dec(hour_raw)
        } else {
            let h = self.dec(hour_raw & 0x7f) % 12;
            h + if hour_raw & 0x80 != 0 { 12 } else { 0 }
        };
        let year = self.dec(self.ram[self.century()]) as i64 * 100 + self.dec(self.ram[0x09]) as i64;
        let days = days_from_civil(year, self.dec(self.ram[0x08]).max(1), self.dec(self.ram[0x07]).max(1));
        let t = days * 86_400 + hour as i64 * 3600 + self.dec(self.ram[0x02]) as i64 * 60 + self.dec(self.ram[0x00]) as i64;
        self.offset = t - self.host_seconds();
    }

    fn periodic_ns(&self) -> Option<u64> {
        let rate = self.ram[REG_A] & 0x0f;
        if rate == 0 || self.ram[REG_B] & B_PIE == 0 {
            return None;
        }
        let rate = if rate < 3 { rate + 7 } else { rate };
        Some(1_000_000_000u64 * (1 << (rate - 1)) / 32_768)
    }

    pub fn ich() -> Rtc {
        Rtc { kind: Kind::Ich, ..Rtc::default() }
    }

    /// An Xbox's, with the pattern by which kernels tell that the clock never lost power.
    pub fn mcpx() -> Rtc {
        let pattern = |i: usize| if i.is_multiple_of(2) { 0x55 } else { 0xaa };
        let mut rtc = Rtc { kind: Kind::Mcpx, upper: std::array::from_fn(pattern), ..Rtc::default() };
        (0x10..0x70).for_each(|i| rtc.ram[i] = pattern(i));
        rtc
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// The battery-backed bytes, both banks.
    pub fn cmos(&self) -> Vec<u8> {
        let mut ram = self.ram;
        ram[..REG_A].fill(0);
        ram[REG_C] = 0;
        [ram, self.upper].concat()
    }

    /// Puts back what `cmos` returned. The time keeps following the host clock.
    pub fn set_cmos(&mut self, data: &[u8]) {
        if let Some((lower, upper)) = data.split_first_chunk::<128>()
            && let Ok(upper) = upper.try_into()
        {
            self.ram = *lower;
            self.upper = upper;
        }
    }

    /// Returns true when an interrupt should be raised on IRQ 8.
    pub fn poll(&mut self, now_ns: u64) -> bool {
        let periodic = self.poll_periodic(now_ns);
        // Reading the host clock costs a time zone lookup, so skip it while nothing listens.
        let second = if self.ram[REG_B] & (B_UIE | B_AIE) != 0 {
            self.poll_second(self.host_seconds())
        } else {
            self.last_second = None;
            false
        };
        periodic || second
    }

    fn poll_periodic(&mut self, now_ns: u64) -> bool {
        let Some(period) = self.periodic_ns() else {
            self.next_periodic_ns = 0;
            self.missed_periodic = 0;
            return false;
        };
        if self.next_periodic_ns == 0 {
            self.next_periodic_ns = now_ns + period;
            return false;
        }
        if now_ns >= self.next_periodic_ns {
            let due = (now_ns - self.next_periodic_ns) / period + 1;
            self.next_periodic_ns += due * period;
            self.missed_periodic = (self.missed_periodic as u64 + due).min(MAX_MISSED) as u32;
        }
        if self.missed_periodic == 0 || self.ram[REG_C] & C_IRQF != 0 {
            return false;
        }
        self.missed_periodic -= 1;
        self.ram[REG_C] |= C_PF | C_IRQF;
        true
    }

    /// Nanoseconds from `now_ns` until the periodic interrupt next needs a poll.
    pub fn next_event_ns(&self, now_ns: u64) -> Option<u64> {
        self.periodic_ns()?;
        if self.missed_periodic > 0 && self.ram[REG_C] & C_IRQF == 0 {
            return Some(0);
        }
        (self.next_periodic_ns != 0).then(|| self.next_periodic_ns.saturating_sub(now_ns))
    }

    /// Sets the update-ended and alarm flags once per RTC second, given the
    /// host clock in local seconds.
    fn poll_second(&mut self, host_seconds: i64) -> bool {
        if self.ram[REG_B] & (B_UIE | B_AIE) == 0 || self.ram[REG_B] & B_SET != 0 {
            self.last_second = None;
            return false;
        }
        let now = host_seconds + self.offset;
        if self.last_second.is_none_or(|s| s == now) {
            self.last_second = Some(now);
            return false;
        }
        self.last_second = Some(now);
        let secs = now.rem_euclid(86_400) as u32;
        let mut flags = C_UF;
        let wanted = [(0x01, secs % 60), (0x03, secs / 60 % 60), (0x05, secs / 3600)];
        if wanted.iter().all(|&(reg, v)| {
            let alarm = self.ram[reg];
            alarm & 0xc0 == 0xc0 || self.alarm_value(reg, alarm) == v
        }) {
            flags |= C_AF;
        }
        let enabled = (self.ram[REG_B] & B_UIE != 0 && flags & C_UF != 0) || (self.ram[REG_B] & B_AIE != 0 && flags & C_AF != 0);
        self.ram[REG_C] |= flags;
        if enabled {
            self.ram[REG_C] |= C_IRQF;
        }
        enabled
    }

    fn alarm_value(&self, reg: usize, raw: u8) -> u32 {
        if reg == 0x05 && self.ram[REG_B] & B_24H == 0 {
            let h = self.dec(raw & 0x7f) % 12;
            return h + if raw & 0x80 != 0 { 12 } else { 0 };
        }
        self.dec(raw)
    }

    /// Whether index `i` holds part of the date or time.
    fn is_time(&self, i: usize) -> bool {
        i <= 0x09 || i == self.century() || (i == CENTURY_PS2 && self.kind == Kind::Virtual)
    }

    pub fn read(&mut self, port: u16) -> u8 {
        match port {
            0x71 | UPPER_DATA if self.kind == Kind::Mcpx && self.index >= 0x80 => self.upper[self.index as usize - 0x80],
            UPPER_DATA if self.kind == Kind::Mcpx => self.read_indexed(),
            0x70 => 0xff,
            INDEX_ALIAS => self.index | self.nmi_off,
            UPPER_INDEX | 0x76 => self.upper_index,
            UPPER_DATA | 0x77 => {
                let v = self.upper[self.upper_index as usize];
                trace("read", self.upper_index | 0x80, v);
                v
            }
            _ => {
                let v = self.read_indexed();
                trace("read", self.index, v);
                v
            }
        }
    }

    fn read_indexed(&mut self) -> u8 {
        let i = self.index as usize;
        match i {
            _ if self.is_time(i) => {
                self.refresh_time();
                self.ram[i]
            }
            REG_A => {
                let uip = (std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_micros())) >= 999_756;
                self.ram[REG_A] & 0x7f | if uip { 0x80 } else { 0 }
            }
            REG_C => {
                let v = self.ram[REG_C];
                self.ram[REG_C] = 0;
                v
            }
            _ => self.ram[i],
        }
    }

    pub fn write(&mut self, port: u16, v: u8) {
        match port {
            UPPER_INDEX if self.kind == Kind::Mcpx => self.index = v,
            0x71 | UPPER_DATA if self.kind == Kind::Mcpx && self.index >= 0x80 => self.upper[self.index as usize - 0x80] = v,
            UPPER_DATA if self.kind == Kind::Mcpx => self.write_indexed(v),
            0x70 | INDEX_ALIAS => {
                self.index = v & 0x7f;
                self.nmi_off = v & 0x80;
            }
            UPPER_INDEX | 0x76 => self.upper_index = v & 0x7f,
            UPPER_DATA | 0x77 => {
                trace("write", self.upper_index | 0x80, v);
                self.upper[self.upper_index as usize] = v;
            }
            _ => {
                trace("write", self.index, v);
                self.write_indexed(v);
            }
        }
    }

    fn write_indexed(&mut self, v: u8) {
        let i = self.index as usize;
        match i {
            REG_A => self.ram[REG_A] = v & 0x7f,
            REG_B => {
                let was_set = self.ram[REG_B] & B_SET != 0;
                if v & B_SET != 0 && !was_set {
                    self.refresh_time();
                }
                self.ram[REG_B] = v;
                if v & B_SET == 0 && was_set {
                    self.commit_time();
                }
            }
            REG_C | REG_D => {}
            _ if self.is_time(i) => {
                self.refresh_time();
                self.ram[i] = v;
                if i == CENTURY_PS2 {
                    self.ram[CENTURY] = v;
                }
                if self.ram[REG_B] & B_SET == 0 {
                    self.commit_time();
                }
            }
            _ => self.ram[i] = v,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates_round_trip() {
        for days in [-1, 0, 11_016, 20_000, 20_773] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }

    #[test]
    fn guest_time_write_sticks() {
        let mut rtc = Rtc::default();
        rtc.write(0x70, 0x09);
        rtc.write(0x71, 0x03);
        rtc.write(0x70, 0x32);
        rtc.write(0x71, 0x20);
        rtc.write(0x70, 0x09);
        assert_eq!(rtc.read(0x71), 0x03);
    }

    #[test]
    fn update_interrupt_fires_once_per_second() {
        let mut rtc = Rtc::default();
        rtc.ram[REG_B] |= B_UIE;
        assert!(!rtc.poll_second(100));
        assert!(!rtc.poll_second(100));
        assert!(rtc.poll_second(101));
        rtc.write(0x70, REG_C as u8);
        assert_eq!(rtc.read(0x71) & (C_IRQF | C_UF), C_IRQF | C_UF);
        assert_eq!(rtc.read(0x71), 0);
        assert!(!rtc.poll_second(101));
    }

    #[test]
    fn update_flag_without_interrupt_when_only_alarm_is_enabled() {
        let mut rtc = Rtc::default();
        rtc.ram[REG_B] = B_24H | B_BINARY | B_AIE;
        rtc.ram[0x01] = 59;
        rtc.ram[0x03] = 0;
        rtc.ram[0x05] = 0;
        rtc.offset = 0;
        assert!(!rtc.poll_second(86_400 - 2));
        assert!(!rtc.poll_second(86_400 - 1));
        rtc.write(0x70, REG_C as u8);
        assert_eq!(rtc.read(0x71), C_UF);
        assert!(rtc.poll_second(86_400 + 59));
        assert_eq!(rtc.read(0x71) & (C_IRQF | C_AF), C_IRQF | C_AF);
    }

    #[test]
    fn alarm_dont_care_bytes_match_every_second() {
        let mut rtc = Rtc::default();
        rtc.ram[REG_B] |= B_AIE;
        for reg in [0x01, 0x03, 0x05] {
            rtc.ram[reg] = 0xff;
        }
        assert!(!rtc.poll_second(7));
        assert!(rtc.poll_second(8));
    }

    fn periodic_rtc(rate: u8) -> Rtc {
        let mut rtc = Rtc::default();
        rtc.ram[REG_A] = 0x20 | rate;
        rtc.ram[REG_B] |= B_PIE;
        rtc
    }

    fn ack(rtc: &mut Rtc) -> u8 {
        rtc.write(0x70, REG_C as u8);
        rtc.read(0x71)
    }

    #[test]
    fn periodic_interrupts_missed_between_polls_are_delivered_on_acknowledge() {
        let mut rtc = periodic_rtc(6);
        let period = rtc.periodic_ns().unwrap();
        assert!(!rtc.poll_periodic(0));
        assert!(rtc.poll_periodic(3 * period + period / 2));
        assert!(!rtc.poll_periodic(3 * period + period / 2));
        assert_eq!(ack(&mut rtc), C_IRQF | C_PF);
        assert!(rtc.poll_periodic(3 * period + period / 2));
        ack(&mut rtc);
        assert!(rtc.poll_periodic(3 * period + period / 2));
        ack(&mut rtc);
        assert!(!rtc.poll_periodic(3 * period + period / 2));
        assert_eq!(rtc.next_event_ns(3 * period + period / 2), Some(period / 2));
    }

    #[test]
    fn periodic_rate_holds_when_polls_come_late() {
        let mut rtc = periodic_rtc(6);
        let period = rtc.periodic_ns().unwrap();
        let poll = period + period / 10;
        rtc.poll_periodic(0);
        let mut fired = 0;
        for i in 1..=1000 {
            while rtc.poll_periodic(i * poll) {
                fired += 1;
                ack(&mut rtc);
            }
        }
        assert_eq!(fired, 1000 * poll / period);
    }

    #[test]
    fn next_periodic_interrupt_waits_for_register_c() {
        let mut rtc = periodic_rtc(15);
        let period = rtc.periodic_ns().unwrap();
        rtc.poll_periodic(0);
        assert!(rtc.poll_periodic(period));
        assert!(!rtc.poll_periodic(2 * period));
        assert_eq!(rtc.next_event_ns(2 * period), Some(period));
        ack(&mut rtc);
        assert_eq!(rtc.next_event_ns(2 * period), Some(0));
        assert!(rtc.poll_periodic(2 * period));
    }

    #[test]
    fn dates_parse_with_and_without_a_time() {
        assert_eq!(parse_date("1970-01-02"), Ok(86_400));
        assert_eq!(parse_date("2001-08-24T13:05"), Ok(998_658_300));
        assert_eq!(parse_date("2001-08-24 13:05:09"), Ok(998_658_309));
        for bad in ["2001-02-29", "2001-13-01", "2001-08-24T24:00", "2001-08", "2001-08-24T13", "1899-12-31"] {
            assert!(parse_date(bad).is_err(), "{bad} would start the guest clock on a date that does not exist");
        }
    }

    #[test]
    fn base_date_shows_in_the_time_registers() {
        let mut rtc = Rtc::default();
        rtc.set_base(parse_date("2001-08-24T13:05").unwrap());
        let mut read = |reg: u8| {
            rtc.write(0x70, reg);
            rtc.read(0x71)
        };
        assert_eq!([read(0x32), read(0x09), read(0x08), read(0x07), read(0x04)], [0x20, 0x01, 0x08, 0x24, 0x13]);
    }

    #[test]
    fn century_is_also_at_the_ps2_location() {
        let mut rtc = Rtc::default();
        rtc.write(0x70, 0x37);
        assert_eq!(rtc.read(0x71), 0x20);
    }

    #[test]
    fn writing_one_field_keeps_the_date() {
        let mut rtc = Rtc::default();
        rtc.write(0x70, 0x00);
        rtc.write(0x71, 0x00);
        rtc.write(0x70, 0x32);
        assert_eq!(rtc.read(0x71), 0x20);
        rtc.write(0x70, 0x08);
        assert_ne!(rtc.read(0x71), 0);
    }

    #[test]
    fn the_xbox_reaches_every_byte_through_one_index() {
        let mut rtc = Rtc::mcpx();
        let mut read = |i: u8| {
            rtc.write(0x72, i);
            rtc.read(0x71)
        };
        let power_was_never_lost = (0x10..0x70).chain(0x80..=0xff).all(|i| read(i) == if i % 2 == 0 { 0x55 } else { 0xaa });
        assert!(power_was_never_lost);
        assert_eq!(read(0x7f), 0x20);
        rtc.write(0x72, 0x80);
        rtc.write(0x71, 0x12);
        assert_eq!((rtc.read(0x71), rtc.cmos()[0x80]), (0x12, 0x12));
    }
}

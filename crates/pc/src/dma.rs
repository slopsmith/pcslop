//! The two cascaded Intel 8237 DMA controllers of a PC: channels 0-3 move
//! bytes, channels 4-7 move 16-bit words, and channel 4 links the second
//! controller to the first. Devices transfer whole buffers at once instead of
//! single bytes on DREQ.

use ide::DmaMemory;

const MODE_AUTOINIT: u8 = 0x10;
const MODE_DECREMENT: u8 = 0x20;
const MODE_TYPE: u8 = 0x0c;
const TYPE_WRITE: u8 = 0x04;
const TYPE_READ: u8 = 0x08;

/// Page register port for each channel, by channel number.
const PAGE_PORTS: [u16; 8] = [0x87, 0x83, 0x81, 0x82, 0x8f, 0x8b, 0x89, 0x8a];

#[derive(Default, Clone, Copy, snapshot::Snap)]
struct Channel {
    base_addr: u16,
    base_count: u16,
    addr: u16,
    count: u16,
    mode: u8,
    page: u8,
}

#[derive(Default, snapshot::Snap)]
struct Controller {
    ch: [Channel; 4],
    flip_flop: bool,
    command: u8,
    /// Bits 0-3: terminal count reached; 4-7: software requests.
    status: u8,
    mask: u8,
    temp: u8,
}

impl Controller {
    fn read(&mut self, reg: u16) -> u8 {
        match reg {
            0..=7 => {
                let c = &self.ch[reg as usize >> 1];
                let v = if reg & 1 == 0 { c.addr } else { c.count };
                let high = self.flip_flop;
                self.flip_flop = !self.flip_flop;
                if high { (v >> 8) as u8 } else { v as u8 }
            }
            8 => {
                let v = self.status;
                self.status &= 0xf0;
                v
            }
            13 => self.temp,
            15 => self.mask | 0xf0,
            _ => 0xff,
        }
    }

    fn write(&mut self, reg: u16, v: u8) {
        match reg {
            0..=7 => {
                let high = self.flip_flop;
                self.flip_flop = !self.flip_flop;
                let c = &mut self.ch[reg as usize >> 1];
                let (base, cur) = if reg & 1 == 0 { (&mut c.base_addr, &mut c.addr) } else { (&mut c.base_count, &mut c.count) };
                *base = if high { *base & 0xff | (v as u16) << 8 } else { *base & 0xff00 | v as u16 };
                *cur = *base;
            }
            8 => self.command = v,
            9 => {
                let bit = 0x10 << (v & 3);
                if v & 4 != 0 { self.status |= bit } else { self.status &= !bit }
            }
            10 => {
                let bit = 1 << (v & 3);
                if v & 4 != 0 { self.mask |= bit } else { self.mask &= !bit }
            }
            11 => self.ch[v as usize & 3].mode = v,
            12 => self.flip_flop = false,
            13 => {
                self.flip_flop = false;
                self.command = 0;
                self.status = 0;
                self.mask = 0x0f;
                self.temp = 0;
            }
            14 => self.mask = 0,
            15 => self.mask = v & 0x0f,
            _ => {}
        }
    }
}

#[derive(Default, snapshot::Snap)]
pub struct Dma {
    ctrl: [Controller; 2],
    /// Page registers at 0x80-0x8f that no channel uses; port 0x80 is the POST code.
    spare_pages: [u8; 16],
}

impl Dma {
    pub fn new() -> Self {
        let mut d = Dma::default();
        d.ctrl[0].mask = 0x0f;
        d.ctrl[1].mask = 0x0f;
        d
    }

    /// True for the ports this device answers: the controllers' registers and the page registers.
    pub fn claims(port: u16) -> bool {
        matches!(port, 0x00..=0x0f | 0x81..=0x8f | 0xc0..=0xdf)
    }

    pub fn read(&mut self, port: u16) -> u8 {
        match port {
            0x00..=0x0f => self.ctrl[0].read(port),
            0xc0..=0xdf if port & 1 == 0 => self.ctrl[1].read((port - 0xc0) >> 1),
            0xc0..=0xdf => 0xff,
            _ => match PAGE_PORTS.iter().position(|&p| p == port) {
                Some(ch) => self.ctrl[ch >> 2].ch[ch & 3].page,
                None => self.spare_pages[(port & 0xf) as usize],
            },
        }
    }

    pub fn write(&mut self, port: u16, v: u8) {
        match port {
            0x00..=0x0f => self.ctrl[0].write(port, v),
            0xc0..=0xdf if port & 1 == 0 => self.ctrl[1].write((port - 0xc0) >> 1, v),
            0xc0..=0xdf => {}
            _ => match PAGE_PORTS.iter().position(|&p| p == port) {
                Some(ch) => self.ctrl[ch >> 2].ch[ch & 3].page = v,
                None => self.spare_pages[(port & 0xf) as usize] = v,
            },
        }
    }

    /// True when channel `ch` is unmasked and set up to write to memory
    /// (`to_memory`) or to read from it.
    pub fn ready(&self, ch: usize, to_memory: bool) -> bool {
        let ctrl = &self.ctrl[ch >> 2];
        let want = if to_memory { TYPE_WRITE } else { TYPE_READ };
        ctrl.mask & 1 << (ch & 3) == 0 && ctrl.command & 4 == 0 && ctrl.ch[ch & 3].mode & MODE_TYPE == want
    }

    /// Moves bytes between `buf` and guest memory on channel `ch`, in the
    /// direction its mode register says, until `buf` is done or the channel
    /// reaches terminal count. Returns how many bytes moved and whether the
    /// channel reached terminal count.
    pub fn transfer(&mut self, ch: usize, mem: &mut dyn DmaMemory, buf: &mut [u8]) -> (usize, bool) {
        let ctrl = &mut self.ctrl[ch >> 2];
        let wide = ch >= 4;
        let unit = if wide { 2 } else { 1 };
        let c = &mut ctrl.ch[ch & 3];
        let ty = c.mode & MODE_TYPE;
        let mut done = 0;
        let mut tc = false;
        while done + unit <= buf.len() {
            let addr = if wide {
                (c.page as u32 & 0xfe) << 16 | (c.addr as u32) << 1
            } else {
                (c.page as u32) << 16 | c.addr as u32
            };
            let chunk = &mut buf[done..done + unit];
            match ty {
                TYPE_WRITE => mem.write_phys(addr, chunk),
                TYPE_READ => mem.read_phys(addr, chunk),
                _ => {}
            }
            done += unit;
            c.addr = if c.mode & MODE_DECREMENT != 0 { c.addr.wrapping_sub(1) } else { c.addr.wrapping_add(1) };
            c.count = c.count.wrapping_sub(1);
            if c.count == 0xffff {
                tc = true;
                ctrl.status |= 1 << (ch & 3);
                if c.mode & MODE_AUTOINIT != 0 {
                    c.addr = c.base_addr;
                    c.count = c.base_count;
                } else {
                    ctrl.mask |= 1 << (ch & 3);
                }
                break;
            }
        }
        (done, tc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Mem(Vec<u8>);

    impl DmaMemory for Mem {
        fn read_phys(&mut self, addr: u32, buf: &mut [u8]) {
            buf.copy_from_slice(&self.0[addr as usize..addr as usize + buf.len()]);
        }
        fn write_phys(&mut self, addr: u32, buf: &[u8]) {
            self.0[addr as usize..addr as usize + buf.len()].copy_from_slice(buf);
        }
    }

    fn program(d: &mut Dma, ch: u16, page: u8, addr: u16, count: u16, mode: u8) {
        d.write(0x0a, 4 | ch as u8);
        d.write(0x0c, 0);
        d.write(0x0b, mode | ch as u8);
        d.write(ch * 2, addr as u8);
        d.write(ch * 2, (addr >> 8) as u8);
        d.write(PAGE_PORTS[ch as usize], page);
        d.write(ch * 2 + 1, count as u8);
        d.write(ch * 2 + 1, (count >> 8) as u8);
        d.write(0x0a, ch as u8);
    }

    #[test]
    fn writes_device_data_to_the_programmed_address() {
        let mut d = Dma::new();
        let mut mem = Mem(vec![0; 0x2_0000]);
        program(&mut d, 2, 1, 0x0010, 3, 0x44);
        assert!(d.ready(2, true));
        let (n, tc) = d.transfer(2, &mut mem, &mut [1, 2, 3, 4]);
        assert_eq!((n, tc), (4, true));
        assert_eq!(&mem.0[0x1_0010..0x1_0014], &[1, 2, 3, 4]);
    }

    #[test]
    fn stops_at_terminal_count_and_masks_the_channel() {
        let mut d = Dma::new();
        let mut mem = Mem(vec![0; 0x1000]);
        program(&mut d, 2, 0, 0x100, 1, 0x44);
        let (n, tc) = d.transfer(2, &mut mem, &mut [9; 8]);
        assert_eq!((n, tc), (2, true));
        assert!(!d.ready(2, true));
        assert_eq!(d.read(0x08) & 0x04, 0x04);
        assert_eq!(d.read(0x08) & 0x04, 0, "reading the status clears terminal count");
    }

    #[test]
    fn reads_memory_for_a_device() {
        let mut d = Dma::new();
        let mut mem = Mem((0..=255).collect());
        program(&mut d, 2, 0, 0x20, 0xff, 0x48);
        let mut buf = [0; 4];
        assert_eq!(d.transfer(2, &mut mem, &mut buf), (4, false));
        assert_eq!(buf, [0x20, 0x21, 0x22, 0x23]);
    }

    #[test]
    fn current_address_and_count_read_back_after_a_transfer() {
        let mut d = Dma::new();
        let mut mem = Mem(vec![0; 0x1000]);
        program(&mut d, 2, 0, 0x100, 0x1ff, 0x44);
        d.transfer(2, &mut mem, &mut [0; 0x10]);
        d.write(0x0c, 0);
        assert_eq!(d.read(0x04) as u16 | (d.read(0x04) as u16) << 8, 0x110);
        assert_eq!(d.read(0x05) as u16 | (d.read(0x05) as u16) << 8, 0x1ef);
    }

    #[test]
    fn autoinit_reloads_the_base_registers() {
        let mut d = Dma::new();
        let mut mem = Mem(vec![0; 0x1000]);
        program(&mut d, 2, 0, 0x100, 1, 0x54);
        d.transfer(2, &mut mem, &mut [0; 2]);
        assert!(d.ready(2, true));
        d.write(0x0c, 0);
        assert_eq!(d.read(0x04), 0x00);
        assert_eq!(d.read(0x04), 0x01);
    }

    #[test]
    fn sixteen_bit_channels_address_words() {
        let mut d = Dma::new();
        let mut mem = Mem(vec![0; 0x4_0000]);
        d.write(0xd4, 4 | 1);
        d.write(0xd8, 0);
        d.write(0xd6, 0x44 | 1);
        d.write(0xc4, 0x00);
        d.write(0xc4, 0x80);
        d.write(0x8b, 0x02);
        d.write(0xc6, 1);
        d.write(0xc6, 0);
        d.write(0xd4, 1);
        assert_eq!(d.transfer(5, &mut mem, &mut [1, 2, 3, 4, 5, 6]), (4, true));
        assert_eq!(&mem.0[0x2_0000 + 0x1_0000..0x2_0000 + 0x1_0004], &[1, 2, 3, 4]);
    }
}

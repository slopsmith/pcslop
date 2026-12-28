//! `silicon.txt` holds what an Xbox's global processor did with 522 short
//! programs, from the difftest goldens of Matt Borgerson's dsp56300 (MIT), less
//! the banks 17, 19, 21 and 23: those raise exceptions, which the core lacks.
//! A `case` line has the first and last address; `=` lines have the registers
//! and memory words that changed since the case before, `~` for back to the
//! start value and `-` for unknown.

use super::*;
use std::collections::HashMap;

struct NoBus;

impl Bus for NoBus {
    fn read(&mut self, _address: u32) -> u32 {
        0
    }

    fn write(&mut self, _memory: &mut Memory, _address: u32, _value: u32) -> bool {
        false
    }
}

fn hex(word: &str) -> u32 {
    u32::from_str_radix(word, 16).unwrap()
}

const REGISTERS: [(&str, u8); 21] = [
    ("sr", reg::SR),
    ("omr", reg::OMR),
    ("la", reg::LA),
    ("lc", reg::LC),
    ("sp", reg::SP),
    ("ssh", reg::SSH),
    ("ssl", reg::SSL),
    ("ep", 0x2a),
    ("sz", 0x38),
    ("sc", reg::SC),
    ("vba", reg::VBA),
    ("x0", reg::X0),
    ("x1", reg::X1),
    ("y0", reg::Y0),
    ("y1", reg::Y1),
    ("a0", reg::A0),
    ("a1", reg::A1),
    ("a2", reg::A2),
    ("b0", reg::B0),
    ("b1", reg::B1),
    ("b2", reg::B2),
];

/// The start values of X, Y and the stack: a factor and an offset for each
/// memory, and the first word of a ramp for each half of the stack.
#[derive(Default)]
struct Fill([u32; 6]);

impl Fill {
    fn word(&self, space: usize, address: u32) -> u32 {
        self.0[space * 2].wrapping_mul(address).wrapping_add(self.0[space * 2 + 1]) & 0xff_ffff
    }

    fn stack(&self, half: usize, slot: u32) -> u32 {
        if self.0[4] == 0 { 0 } else { self.0[4 + half] + slot - 1 }
    }

    fn of(&self, key: &str) -> u32 {
        let at = hex(&key[2..]);
        match &key[..2] {
            "xm" => self.word(0, at),
            "ym" => self.word(1, at),
            "sh" => self.stack(0, at),
            "sl" => self.stack(1, at),
            _ => 0,
        }
    }
}

fn value(core: &mut Core, key: &str) -> u32 {
    if let Some(&(_, r)) = REGISTERS.iter().find(|(name, _)| *name == key) {
        return core.get(r);
    }
    match key.split_at(1) {
        ("p", "c") => core.pc,
        ("r", n) => core.get(reg::R0 + hex(n) as u8),
        ("n", n) => core.get(reg::N0 + hex(n) as u8),
        ("m", n) => core.get(reg::M0 + hex(n) as u8),
        _ => match key.split_at(2) {
            ("xm", a) => core.memory.x(hex(a)),
            ("ym", a) => core.memory.y(hex(a)),
            ("pm", a) => core.memory.p(hex(a)),
            ("sh", slot) => core.stack[hex(slot) as usize][0],
            (_, slot) => core.stack[hex(slot) as usize][1],
        },
    }
}

#[test]
fn programs_leave_what_they_leave_on_an_xbox() {
    let mut core = Core::new(Memory::new(0x1000, 0x800, 0x1000));
    let mut fill = Fill::default();
    let mut expected: HashMap<&str, &str> = HashMap::new();
    let mut failures = Vec::new();
    let (mut bank, mut case, mut cases) = ("", "", 0);
    for line in include_str!("silicon.txt").lines().chain(["end"]) {
        let words: Vec<&str> = line.split(' ').collect();
        if words[0] != "=" && !case.is_empty() {
            for (key, want) in &expected {
                let want = match *want {
                    "-" => continue,
                    "~" => fill.of(key),
                    want => hex(want),
                };
                let got = value(&mut core, key);
                if got != want {
                    failures.push(format!("{bank} {case} {key}: {got:06x}, on the Xbox {want:06x}"));
                }
            }
            case = "";
        }
        match words[0] {
            "bank" => {
                bank = words[1];
                core = Core::new(Memory::new(0x1000, 0x800, 0x1000));
                fill = Fill::default();
                expected.clear();
            }
            "fill" => {
                fill = Fill(std::array::from_fn(|i| hex(words[i + 1])));
                for a in 0..0xc00 {
                    core.memory.set_x(a, fill.word(0, a));
                }
                for a in 0..0x800 {
                    core.memory.set_y(a, fill.word(1, a));
                }
                for slot in 1..16 {
                    core.stack[slot as usize] = [fill.stack(0, slot), fill.stack(1, slot)];
                }
            }
            "P" | "X" | "Y" => {
                for (i, word) in words[2..].iter().enumerate() {
                    let address = hex(words[1]) + i as u32;
                    match words[0] {
                        "P" => core.memory.set_p(address, hex(word)),
                        "X" => core.memory.set_x(address, hex(word)),
                        _ => core.memory.set_y(address, hex(word)),
                    }
                }
            }
            "case" => {
                case = words[1];
                cases += 1;
                core.pc = hex(words[2]);
                let mut steps = 0;
                while core.pc != hex(words[3]) && steps < 20_000 {
                    core.step(&mut NoBus);
                    steps += 1;
                }
            }
            "=" => {
                expected.extend(words[1..].iter().map(|pair| pair.split_once('=').unwrap()));
            }
            _ => {}
        }
    }
    assert!(failures.is_empty(), "{cases} cases, {} differences:\n{}", failures.len(), failures.join("\n"));
}

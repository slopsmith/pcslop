//! What drives the guest's gamepads: game controllers, the keyboard and the `pad` command.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use pc::Board;
use usb::{Control, GamepadState, MemoryUnit, XBOX_CONTROLLER_SLOTS, button, pressure};

pub const USAGE: &str = "pad [N] NAME[+NAME] [down|up|VALUE] | pad plug|unplug [N] | pad [N] insert SLOT PATH | pad [N] eject SLOT | pad";
/// How long a tapped control stays down.
const TAP: Duration = Duration::from_millis(100);
const STEP: Duration = Duration::from_millis(25);

/// One control of controller `pad` (0-based) that goes to `value`, and how long it stays there at least.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Move {
    pub pad: usize,
    pub control: Control,
    pub value: i32,
    pub hold: Duration,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Command {
    Show,
    Plug(usize),
    Unplug(usize),
    /// Puts a memory unit's file into an expansion slot, or empties the slot.
    Insert(usize, usize, Option<PathBuf>),
    Moves(Vec<Move>),
}

/// Counted from 1 on the outside.
fn number(s: &str, last: usize, what: &str) -> Result<usize, String> {
    s.parse().ok().filter(|n| (1..=last).contains(n)).map(|n: usize| n - 1).ok_or_else(|| format!("{what} are 1 to {last}, not {s:?}"))
}

pub fn parse(rest: &str) -> Result<Command, String> {
    let rest = rest.trim();
    let usage = || format!("usage: {USAGE}");
    let numbered = rest.split_once(' ').filter(|(n, _)| n.parse::<i64>().is_ok());
    let (pad, rest) = match numbered {
        Some((n, rest)) => (number(n, 4, "gamepads")?, rest.trim()),
        None => (0, rest),
    };
    let (what, arg) = rest.split_once(' ').map_or((rest, ""), |(w, a)| (w, a.trim()));
    let slot = |s| number(s, XBOX_CONTROLLER_SLOTS, "slots");
    let which = || if arg.is_empty() { Ok(pad) } else { number(arg, 4, "gamepads") };
    Ok(match what {
        "" => Command::Show,
        "plug" => Command::Plug(which()?),
        "unplug" => Command::Unplug(which()?),
        "insert" => {
            let (n, path) = arg.split_once(' ').ok_or_else(usage)?;
            Command::Insert(pad, slot(n)?, Some(path.trim().into()))
        }
        "eject" => Command::Insert(pad, slot(arg)?, None),
        names => {
            let controls = names.split('+').map(|n| Control::by_name(n).ok_or_else(|| format!("no control {n:?} on a gamepad; {}", usage())));
            let controls: Vec<Control> = controls.collect::<Result<_, _>>()?;
            let to = |value: fn(Control) -> i32| controls.iter().map(move |&c| Move { pad, control: c, value: value(c), hold: STEP });
            let mut moves: Vec<Move> = match arg {
                "" | "down" => to(Control::full).collect(),
                "up" => to(|_| 0).collect(),
                v => {
                    let value = v.parse().map_err(|_| usage())?;
                    to(Control::full).map(|m| Move { value, ..m }).collect()
                }
            };
            if arg.is_empty() {
                if let Some(last) = moves.last_mut() {
                    last.hold = TAP;
                }
                moves.extend(to(|_| 0));
            }
            Command::Moves(moves)
        }
    })
}

pub fn apply(board: &mut Board, m: &Move) {
    if let Some(g) = board.gamepad_mut(m.pad) {
        let mut state = g.gamepad().state();
        state.set(m.control, m.value);
        g.gamepad_mut().input(state);
    }
}

pub fn missing(n: usize) -> String {
    format!("gamepad {} is not plugged in", n + 1)
}

/// Runs the commands that answer at once.
pub fn run(board: &mut Board, command: Command) -> Result<String, String> {
    match command {
        Command::Show => return Ok(show(board)),
        Command::Plug(n) => board.plug_gamepad(n)?,
        Command::Unplug(n) => board.unplug_gamepad(n),
        Command::Insert(n, slot, path) => {
            let pad = board.gamepad_mut(n).ok_or_else(|| missing(n))?;
            let open = |p: PathBuf| MemoryUnit::open(&p).map_err(|e| format!("cannot open {}: {e}", p.display()));
            pad.insert(slot, path.map(open).transpose()?);
        }
        Command::Moves(moves) => moves.iter().for_each(|m| apply(board, m)),
    }
    Ok("ok".into())
}

/// On a machine without a keyboard, its keys are gamepad 1. The layout is xemu's.
fn key_control(code: u16) -> Option<(Control, i32)> {
    use Control::*;
    const MAX: i32 = i16::MAX as i32;
    Some(match code {
        0x1e => (Pressure(pressure::A), 255),
        0x30 => (Pressure(pressure::B), 255),
        0x2d => (Pressure(pressure::X), 255),
        0x15 => (Pressure(pressure::Y), 255),
        0x02 => (Pressure(pressure::WHITE), 255),
        0x03 => (Pressure(pressure::BLACK), 255),
        0x04 => (Button(button::LEFT_STICK), 1),
        0x05 => (Button(button::RIGHT_STICK), 1),
        0x0e => (Button(button::BACK), 1),
        0x1c => (Button(button::START), 1),
        0xe048 => (Button(button::UP), 1),
        0xe050 => (Button(button::DOWN), 1),
        0xe04b => (Button(button::LEFT), 1),
        0xe04d => (Button(button::RIGHT), 1),
        // E, S, D and F are the left stick, I, J, K and L the right one.
        0x12 => (Stick(1), MAX),
        0x1f => (Stick(0), -MAX),
        0x20 => (Stick(1), -MAX),
        0x21 => (Stick(0), MAX),
        0x17 => (Stick(3), MAX),
        0x24 => (Stick(2), -MAX),
        0x25 => (Stick(3), -MAX),
        0x26 => (Stick(2), MAX),
        0x11 => (Pressure(pressure::LEFT_TRIGGER), 255),
        0x18 => (Pressure(pressure::RIGHT_TRIGGER), 255),
        _ => return None,
    })
}

fn state_of_keys(held: &BTreeSet<u16>) -> GamepadState {
    held.iter().filter_map(|&code| key_control(code)).fold(GamepadState::default(), |state, (control, v)| {
        let mut one = GamepadState::default();
        one.set(control, v);
        state.merge(&one)
    })
}

/// What the player at the Mac holds down.
#[derive(Default)]
pub struct Players {
    keys: BTreeSet<u16>,
    first: GamepadState,
}

impl Players {
    /// Passes on a key: to gamepad 1 if the machine has no keyboard.
    pub fn key(&mut self, board: &mut Board, code: u16, down: bool) {
        if !board.only_gamepads() {
            return board.key(code, down);
        }
        let changed = if down { self.keys.insert(code) } else { self.keys.remove(&code) };
        if changed {
            input(board, 0, self.first.merge(&state_of_keys(&self.keys)));
        }
    }

    pub fn gamepad(&mut self, board: &mut Board, n: usize, state: GamepadState) {
        match n {
            0 => {
                self.first = state;
                input(board, 0, state.merge(&state_of_keys(&self.keys)));
            }
            _ => input(board, n, state),
        }
    }
}

fn input(board: &mut Board, n: usize, state: GamepadState) {
    if let Some(g) = board.gamepad_mut(n) {
        g.gamepad_mut().input(state);
    }
}

/// Gives a console a gamepad for each of the `count` game controllers, and one in any case.
pub fn follow_host(board: &mut Board, count: usize) {
    if !board.only_gamepads() {
        return;
    }
    for n in 1..4 {
        if n >= count {
            board.unplug_gamepad(n);
        } else if let Err(e) = board.plug_gamepad(n) {
            eprintln!("{e}");
        }
    }
}

fn show(board: &Board) -> String {
    let lines = (0..4).filter_map(|n| {
        let pad = board.gamepad(n)?;
        let (g, [left, right]) = (pad.gamepad().state(), pad.gamepad().rumble());
        let held: Vec<&str> = Control::NAMES.iter().filter(|(_, c)| matches!(c, Control::Button(bit) if g.buttons & bit != 0)).map(|c| c.0).collect();
        let mut line = format!("pad {}: held [{}] pressures {:?} sticks {:?} rumble {left} {right}", n + 1, held.join(" "), g.pressures, g.sticks);
        for slot in 0..XBOX_CONTROLLER_SLOTS {
            if let Some(u) = pad.memory_unit(slot) {
                line += &format!(" slot {}: {}", slot + 1, u.path().display());
            }
        }
        Some(line)
    });
    let lines: Vec<String> = lines.collect();
    if lines.is_empty() { "no gamepad is plugged in".into() } else { lines.join("\n") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moves(line: &str) -> Vec<(usize, Control, i32)> {
        match parse(line) {
            Ok(Command::Moves(m)) => m.iter().map(|m| (m.pad, m.control, m.value)).collect(),
            other => panic!("{line}: {other:?}"),
        }
    }

    #[test]
    fn a_name_alone_taps_the_control_and_a_value_leaves_it_there() {
        let [a, start, lx] = ["a", "start", "lx"].map(|n| Control::by_name(n).unwrap());
        assert_eq!(moves("a+start"), [(0, a, 255), (0, start, 1), (0, a, 0), (0, start, 0)]);
        assert_eq!(moves("2 start down"), [(1, start, 1)]);
        assert_eq!(moves("start up"), [(0, start, 0)]);
        assert_eq!(moves("lx -32768"), [(0, lx, -32768)]);
    }

    #[test]
    fn opposite_keys_cancel_out_and_others_add_up() {
        let state = |keys: &[u16]| state_of_keys(&keys.iter().copied().collect());
        let [e, s, d, a] = ["e", "s", "d", "a"].map(|k| crate::keys::by_name(k).unwrap());
        assert_eq!(state(&[e, d]), GamepadState::default());
        let g = state(&[e, s, a]);
        assert_eq!((g.sticks, g.pressures[pressure::A]), ([-i16::MAX, i16::MAX, 0, 0], 255));
    }

    #[test]
    fn gamepads_and_slots_count_from_one() {
        assert_eq!(parse(""), Ok(Command::Show));
        assert_eq!(parse("plug"), Ok(Command::Plug(0)));
        assert_eq!(parse("unplug 4"), Ok(Command::Unplug(3)));
        assert_eq!(parse("2 insert 1 /tmp/my unit.img"), Ok(Command::Insert(1, 0, Some("/tmp/my unit.img".into()))));
        assert_eq!(parse("eject 2"), Ok(Command::Insert(0, 1, None)));
        for wrong in ["0 a", "plug 5", "insert 3 x", "insert 1", "eject", "z", "a sideways"] {
            assert!(parse(wrong).is_err(), "{wrong:?}");
        }
    }
}

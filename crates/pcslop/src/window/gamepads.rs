//! Real game controllers through Apple's GameController framework, and their
//! motors through Core Haptics.

use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, msg_send};
use objc2_core_haptics::{
    CHHapticDynamicParameter, CHHapticEngine, CHHapticEvent, CHHapticEventParameter, CHHapticEventParameterIDHapticIntensity,
    CHHapticEventParameterIDHapticSharpness, CHHapticEventTypeHapticContinuous, CHHapticPattern, CHHapticPatternPlayer,
};
use objc2_foundation::{NSArray, NSError};
use objc2_game_controller::{
    GCController, GCControllerButtonInput, GCControllerElement, GCExtendedGamepad, GCHapticDurationInfinite, GCHapticsLocality,
    GCHapticsLocalityLeftHandle, GCHapticsLocalityRightHandle,
};
use usb::{GamepadState, button, pressure};

use crate::{Event, Shared};

const GAMEPADS: usize = 4;

type Player = Retained<ProtocolObject<dyn CHHapticPatternPlayer>>;

/// One motor of a game controller.
struct Motor {
    engine: Retained<CHHapticEngine>,
    sharpness: f32,
    player: Option<Player>,
    strength: u16,
}

impl Motor {
    fn new(controller: &GCController, handle: &GCHapticsLocality, sharpness: f32) -> Option<Motor> {
        let haptics = unsafe { controller.haptics() }?;
        // The bindings leave this method out on macOS.
        let engine: Option<Retained<CHHapticEngine>> = unsafe { msg_send![&*haptics, createEngineWithLocality: handle] };
        let engine = engine?;
        unsafe { engine.startAndReturnError() }.ok()?;
        Some(Motor { engine, sharpness, player: None, strength: 0 })
    }

    fn run(&mut self, strength: u16) -> Result<(), Retained<NSError>> {
        if strength == self.strength {
            return Ok(());
        }
        self.strength = strength;
        if let Some(p) = self.player.take() {
            unsafe { p.stopAtTime_error(0.0) }?;
        }
        if strength > 0 {
            self.player = Some(self.start(strength as f32 / u16::MAX as f32)?);
        }
        Ok(())
    }

    fn start(&self, intensity: f32) -> Result<Player, Retained<NSError>> {
        unsafe {
            let parameter = |id, v| CHHapticEventParameter::initWithParameterID_value(CHHapticEventParameter::alloc(), id, v);
            let parameters = NSArray::from_retained_slice(&[
                parameter(CHHapticEventParameterIDHapticIntensity, intensity),
                parameter(CHHapticEventParameterIDHapticSharpness, self.sharpness),
            ]);
            let event = CHHapticEvent::initWithEventType_parameters_relativeTime_duration(
                CHHapticEvent::alloc(),
                CHHapticEventTypeHapticContinuous,
                &parameters,
                0.0,
                GCHapticDurationInfinite as f64,
            );
            let events = NSArray::from_retained_slice(&[event]);
            let none = NSArray::<CHHapticDynamicParameter>::new();
            let pattern = CHHapticPattern::initWithEvents_parameters_error(CHHapticPattern::alloc(), &events, &none)?;
            let player = self.engine.createPlayerWithPattern_error(&pattern)?;
            player.startAtTime_error(0.0)?;
            Ok(player)
        }
    }
}

struct Host {
    controller: Retained<GCController>,
    sent: GamepadState,
    /// The left and the right one, once the guest used them.
    motors: Option<[Option<Motor>; 2]>,
}

impl Host {
    fn new(controller: Retained<GCController>, shared: &Arc<Shared>) -> Host {
        let shared = shared.clone();
        let wake = RcBlock::new(move |_: NonNull<GCExtendedGamepad>, _: NonNull<GCControllerElement>| shared.wake());
        if let Some(g) = unsafe { controller.extendedGamepad() } {
            unsafe { g.setValueChangedHandler(RcBlock::as_ptr(&wake)) };
        }
        Host { controller, sent: GamepadState::default(), motors: None }
    }

    fn state(&self) -> GamepadState {
        unsafe { self.controller.extendedGamepad() }.map_or_else(GamepadState::default, |g| read(&g))
    }

    fn rumble(&mut self, strengths: [u16; 2]) {
        if strengths == [0; 2] && self.motors.is_none() {
            return;
        }
        let motors = self.motors.get_or_insert_with(|| unsafe {
            [Motor::new(&self.controller, GCHapticsLocalityLeftHandle, 0.1), Motor::new(&self.controller, GCHapticsLocalityRightHandle, 0.9)]
        });
        for (motor, strength) in motors.iter_mut().zip(strengths) {
            if let Some(m) = motor
                && let Err(e) = m.run(strength)
            {
                eprintln!("gamepad: cannot rumble: {}", e.localizedDescription());
                *motor = None;
            }
        }
    }
}

fn read(g: &GCExtendedGamepad) -> GamepadState {
    let mut s = GamepadState::default();
    unsafe {
        let dpad = g.dpad();
        let down = |b: Option<Retained<GCControllerButtonInput>>| b.is_some_and(|b| b.isPressed());
        for (bit, held) in [
            (button::UP, dpad.up().isPressed()),
            (button::DOWN, dpad.down().isPressed()),
            (button::LEFT, dpad.left().isPressed()),
            (button::RIGHT, dpad.right().isPressed()),
            (button::START, g.buttonMenu().isPressed()),
            (button::BACK, down(g.buttonOptions())),
            (button::LEFT_STICK, down(g.leftThumbstickButton())),
            (button::RIGHT_STICK, down(g.rightThumbstickButton())),
        ] {
            if held {
                s.buttons |= bit;
            }
        }
        for (n, b) in [
            (pressure::A, g.buttonA()),
            (pressure::B, g.buttonB()),
            (pressure::X, g.buttonX()),
            (pressure::Y, g.buttonY()),
            (pressure::WHITE, g.leftShoulder()),
            (pressure::BLACK, g.rightShoulder()),
            (pressure::LEFT_TRIGGER, g.leftTrigger()),
            (pressure::RIGHT_TRIGGER, g.rightTrigger()),
        ] {
            s.pressures[n] = (b.value() * u8::MAX as f32) as u8;
        }
        let (left, right) = (g.leftThumbstick(), g.rightThumbstick());
        s.sticks = [left.xAxis(), left.yAxis(), right.xAxis(), right.yAxis()].map(|a| (a.value() * i16::MAX as f32) as i16);
    }
    s
}

#[derive(Default)]
pub struct Gamepads {
    hosts: Vec<Host>,
}

impl Gamepads {
    /// Passes on what changed on the controllers, and to them how hard to rumble.
    pub fn poll(&mut self, tx: &Sender<Event>, shared: &Arc<Shared>, focused: bool) {
        let mut now = unsafe { GCController::controllers() }.to_vec();
        now.retain(|c| unsafe { c.extendedGamepad() }.is_some());
        now.truncate(GAMEPADS);
        if now.len() != self.hosts.len() || now.iter().zip(&self.hosts).any(|(c, h)| *c != h.controller) {
            for n in 0..self.hosts.len() {
                let _ = tx.send(Event::Gamepad(n, GamepadState::default()));
            }
            self.hosts = now.into_iter().map(|c| Host::new(c, shared)).collect();
            let _ = tx.send(Event::HostGamepads(self.hosts.len()));
        }
        for (n, host) in self.hosts.iter_mut().enumerate() {
            let state = if focused { host.state() } else { GamepadState::default() };
            if state != host.sent {
                host.sent = state;
                let _ = tx.send(Event::Gamepad(n, state));
            }
            let strengths = shared.rumble[n].load(Ordering::Relaxed);
            host.rumble([(strengths >> 16) as u16, strengths as u16]);
        }
    }
}

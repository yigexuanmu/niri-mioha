//! Acting with the user's own mouse and keyboard.
//!
//! The input takes the same path as that of a real mouse and keyboard, through
//! [`State::process_input_event()`], so it reaches everything they reach: apps that only handle one
//! seat, X11 apps, panels, and niri's own binds. In return the user's cursor and focus move, so the
//! user always comes first: an action waits until they've stopped using their devices, and ends as
//! soon as they use them again.

use std::any::TypeId;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use smithay::backend::input::{
    Axis, AxisRelativeDirection, AxisSource, ButtonState, Device, DeviceCapability, Event,
    InputBackend, InputEvent, InputTime, KeyState, KeyboardKeyEvent, Keycode, PointerAxisEvent,
    PointerButtonEvent, PointerMotionEvent, UnusedEvent,
};
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point};
use smithay::wayland::pointer_constraints::{with_pointer_constraint, PointerConstraint};

use super::script::Subject;
use super::Target;
use crate::input::backend_ext::{NiriInputBackend, NiriInputDevice};
use crate::niri::State;

/// How long the user's devices must have been unused before an action.
pub(super) const USER_IDLE: Duration = Duration::from_secs(1);

/// The mouse moving less than this within [`NUDGE_TIME`] is a nudge of the desk, not the user.
const NUDGE: f64 = 8.;
const NUDGE_TIME: Duration = Duration::from_millis(300);

/// What the user does with their real devices.
#[derive(Default)]
pub struct UserInput {
    /// When the user last used a device.
    last: Option<Instant>,
    /// Start and distance of the mouse motion that may still be a nudge.
    motion: Option<(Instant, f64)>,
    /// Keys and buttons that the user holds down.
    down: HashSet<Down>,
    /// Buttons that an action pressed for dragging and left pressed.
    drag: Vec<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Down {
    Key(Keycode),
    Button(u32),
}

impl UserInput {
    /// Whether the user uses their devices right now.
    pub(super) fn is_active(&self) -> bool {
        !self.down.is_empty() || self.last.is_some_and(|last| last.elapsed() < USER_IDLE)
    }

    pub(super) fn is_dragging(&self) -> bool {
        !self.drag.is_empty()
    }

    /// Takes in an event of a real device, and returns whether the user is behind it.
    fn note<I: InputBackend>(&mut self, event: &InputEvent<I>) -> bool {
        match event {
            InputEvent::Keyboard { event } => self.note_down(
                Down::Key(event.key_code()),
                event.state() == KeyState::Pressed,
            ),
            InputEvent::PointerButton { event } => self.note_down(
                Down::Button(event.button_code()),
                event.state() == ButtonState::Pressed,
            ),
            InputEvent::PointerMotion { event } => {
                let now = Instant::now();
                let delta = event.delta();
                let (start, distance) = self
                    .motion
                    .filter(|(start, _)| now - *start < NUDGE_TIME)
                    .unwrap_or((now, 0.));
                let distance = distance + delta.x.hypot(delta.y);
                self.motion = Some((start, distance));
                if distance < NUDGE {
                    return false;
                }
            }
            InputEvent::DeviceRemoved { .. } => {
                // Its keys won't be released anymore.
                self.down.clear();
                return false;
            }
            InputEvent::DeviceAdded { .. }
            | InputEvent::SwitchToggle { .. }
            | InputEvent::Special(_) => return false,
            _ => (),
        }

        self.last = Some(Instant::now());
        true
    }

    fn note_down(&mut self, down: Down, pressed: bool) {
        if pressed {
            self.down.insert(down);
        } else {
            self.down.remove(&down);
        }
    }
}

impl State {
    /// Notes input from the user's real devices, which takes over from an action that is using
    /// them.
    pub fn agent_on_user_input<I: NiriInputBackend + 'static>(&mut self, event: &InputEvent<I>) {
        if TypeId::of::<I>() == TypeId::of::<AgentInput>() {
            return;
        }
        let Some(agent) = &mut self.niri.agent else {
            return;
        };
        if !agent.user_input.note(event) {
            return;
        }

        // Before the user's event is handled, so that it doesn't combine with keys and buttons
        // that the action holds.
        self.agent_interrupt_user_script();
        for button in std::mem::take(&mut self.agent().user_input.drag) {
            self.agent_user_button_event(button, ButtonState::Released);
        }
    }

    /// Checks that the user's devices can act on the window at all.
    pub(super) fn agent_check_user(&self, target: Option<&Target>) -> Result<(), String> {
        if self.niri.is_locked() {
            return Err(String::from("the session is locked"));
        }
        if target.is_some_and(|target| super::is_agent_surface(&target.toplevel)) {
            return Err(String::from(
                "this window belongs to an app launched for the agent; act on it without --user",
            ));
        }
        Ok(())
    }

    /// Focuses the window, which brings it into view.
    pub(super) fn agent_reveal(&mut self, target: &Target) {
        self.niri.layout.close_overview();

        let focused = self.niri.layout.focus().map(|mapped| &mapped.window);
        if focused != Some(&target.window) || self.niri.layout.is_grid_overview_open() {
            self.focus_window(&target.window);
        }
        self.niri.layer_shell_on_demand_focus = None;
        self.update_keyboard_focus();
    }

    /// Whether the window is where it's going to stay.
    pub(super) fn agent_is_in_view(&mut self, target: &Target) -> bool {
        self.niri.advance_animations();
        self.niri
            .layout
            .window_render_loc(&target.window)
            .is_some_and(|(output, _)| !self.niri.layout.are_animations_ongoing(Some(output)))
    }

    /// Finds the point in the global space, and checks that input there reaches the target.
    pub(super) fn agent_user_point(
        &self,
        subject: &Subject,
        target: Option<&Target>,
        pos: Point<f64, Logical>,
    ) -> Result<Point<f64, Logical>, String> {
        let (output, loc) = match target {
            Some(target) => self
                .niri
                .layout
                .window_render_loc(&target.window)
                .map(|(output, loc)| (output.clone(), loc + pos))
                .ok_or_else(|| format!("{subject} is not on screen"))?,
            None => match subject {
                Subject::Output(output) => (output.clone(), pos),
                Subject::Window(_) => return Err(format!("{subject} was not found")),
            },
        };
        let geo = self
            .niri
            .global_space
            .output_geometry(&output)
            .ok_or_else(|| format!("output {} is gone", output.name()))?
            .to_f64();
        let global = loc + geo.loc;

        let (x, y) = (pos.x, pos.y);
        if !geo.contains(global) {
            return Err(format!("point ({x}, {y}) of {subject} is off screen"));
        }

        let Some(target) = target else {
            return Ok(global);
        };
        let under = self.niri.contents_under(global);
        let hit = under
            .surface
            .as_ref()
            .is_some_and(|(surface, _)| self.agent_is_part_of(surface, &target.toplevel));
        if hit {
            return Ok(global);
        }

        let cover = if let Some((window, _)) = &under.window {
            let toplevel = window.toplevel().unwrap().wl_surface();
            match self.niri.layout.find_window_and_output(toplevel) {
                Some((mapped, _)) if mapped.window != target.window => {
                    format!("window {}", mapped.id().get())
                }
                _ => String::from("nothing that takes input"),
            }
        } else if let Some(layer) = &under.layer {
            format!("the layer surface \"{}\"", layer.namespace())
        } else {
            String::from("nothing that takes input")
        };
        Err(format!(
            "there is {cover} at point ({x}, {y}) of {subject}, so input there would not reach it"
        ))
    }

    /// Whether a surface belongs to the window, directly or in one of its popups.
    fn agent_is_part_of(&self, surface: &WlSurface, toplevel: &WlSurface) -> bool {
        &self.niri.find_root_shell_surface(surface) == toplevel
    }

    /// Whether an app holds the user's pointer in place, and the pointer is in the target.
    pub(super) fn agent_user_pointer_locked(
        &self,
        target: Option<&Target>,
    ) -> Result<bool, String> {
        let pointer = self.niri.seat.get_pointer().unwrap();
        let Some((surface, _)) = &self.niri.pointer_contents.surface else {
            return Ok(false);
        };
        if !is_pointer_locked(surface, &pointer) {
            return Ok(false);
        }
        if target.is_some_and(|target| !self.agent_is_part_of(surface, &target.toplevel)) {
            return Err(String::from(
                "another window has locked the pointer in place",
            ));
        }
        Ok(true)
    }

    /// Moves the user's pointer to a point in the global space.
    pub(super) fn agent_user_move_to(&mut self, pos: Point<f64, Logical>) -> Result<(), String> {
        let pointer = self.niri.seat.get_pointer().unwrap();
        // A real mouse gets there in many small motions, and some of them matter:
        // - After a menu closed, the first one only ends its grab and leaves the pointer in place.
        // - When a motion enters an X11 window, Xwayland adds the distance it covered to where it
        //   entered. The next motion, even one in place, corrects that.
        for _ in 0..3 {
            let delta = pos - pointer.current_location();
            self.agent_user_move_by(delta);
            if delta.x.abs().max(delta.y.abs()) <= 1. {
                return Ok(());
            }
        }
        Err(String::from("an app keeps the pointer from moving there"))
    }

    /// Whether the user's pointer is in the target.
    pub(super) fn agent_user_pointer_is_in(&self, target: &Target) -> bool {
        let surface = self.niri.pointer_contents.surface.as_ref();
        surface.is_some_and(|(surface, _)| self.agent_is_part_of(surface, &target.toplevel))
    }

    pub(super) fn agent_user_move_by(&mut self, delta: Point<f64, Logical>) {
        // Windows may have moved since the pointer last did.
        self.refresh_pointer_contents();
        self.process_input_event(InputEvent::<AgentInput>::PointerMotion {
            event: Motion(InputTime::now(), delta),
        });
    }

    pub(super) fn agent_user_button_event(&mut self, button: u32, state: ButtonState) {
        self.process_input_event(InputEvent::<AgentInput>::PointerButton {
            event: Button(InputTime::now(), button, state),
        });
    }

    /// Presses or releases a button that stays that way after the action, for dragging.
    pub(super) fn agent_user_drag(
        &mut self,
        button: u32,
        state: ButtonState,
    ) -> Result<(), String> {
        let drag = &mut self.agent().user_input.drag;
        let idx = drag.iter().position(|b| *b == button);
        match (state, idx) {
            (ButtonState::Pressed, None) => drag.push(button),
            (ButtonState::Released, Some(idx)) => {
                drag.remove(idx);
            }
            (ButtonState::Pressed, Some(_)) => return Err(String::from("already pressed")),
            (ButtonState::Released, None) => {
                return Err(String::from(
                    "the button is not pressed; using the mouse or keyboard releases it",
                ))
            }
        }
        self.agent_user_button_event(button, state);
        Ok(())
    }

    pub(super) fn agent_user_scroll(&mut self, dx: f64, dy: f64) {
        self.process_input_event(InputEvent::<AgentInput>::PointerAxis {
            event: Scroll(InputTime::now(), dx, dy),
        });
    }

    pub(super) fn agent_user_key_event(&mut self, code: Keycode, state: KeyState) {
        self.process_input_event(InputEvent::<AgentInput>::Keyboard {
            event: Key(InputTime::now(), code, state),
        });
    }
}

/// Whether an active constraint locks the pointer in place on the surface.
pub(super) fn is_pointer_locked(
    surface: &WlSurface,
    pointer: &smithay::input::pointer::PointerHandle<State>,
) -> bool {
    with_pointer_constraint(surface, pointer, |constraint| {
        constraint.is_some_and(|constraint| {
            constraint.is_active() && matches!(&*constraint, PointerConstraint::Locked(_))
        })
    })
}

/// Input events that niri makes up for an action.
pub struct AgentInput;

#[derive(PartialEq, Eq, Hash)]
pub struct AgentDevice;

pub struct Key(InputTime, Keycode, KeyState);
pub struct Motion(InputTime, Point<f64, Logical>);
pub struct Button(InputTime, u32, ButtonState);
pub struct Scroll(InputTime, f64, f64);

impl InputBackend for AgentInput {
    type Device = AgentDevice;

    type KeyboardKeyEvent = Key;
    type PointerAxisEvent = Scroll;
    type PointerButtonEvent = Button;
    type PointerMotionEvent = Motion;
    type PointerMotionAbsoluteEvent = UnusedEvent;

    type GestureSwipeBeginEvent = UnusedEvent;
    type GestureSwipeUpdateEvent = UnusedEvent;
    type GestureSwipeEndEvent = UnusedEvent;
    type GesturePinchBeginEvent = UnusedEvent;
    type GesturePinchUpdateEvent = UnusedEvent;
    type GesturePinchEndEvent = UnusedEvent;
    type GestureHoldBeginEvent = UnusedEvent;
    type GestureHoldEndEvent = UnusedEvent;

    type TouchDownEvent = UnusedEvent;
    type TouchUpEvent = UnusedEvent;
    type TouchMotionEvent = UnusedEvent;
    type TouchCancelEvent = UnusedEvent;
    type TouchFrameEvent = UnusedEvent;
    type TabletToolAxisEvent = UnusedEvent;
    type TabletToolProximityEvent = UnusedEvent;
    type TabletToolTipEvent = UnusedEvent;
    type TabletToolButtonEvent = UnusedEvent;
    type TabletPadButtonEvent = UnusedEvent;
    type TabletPadRingEvent = UnusedEvent;
    type TabletPadStripEvent = UnusedEvent;

    type SwitchToggleEvent = UnusedEvent;

    type SpecialEvent = UnusedEvent;
}

impl Device for AgentDevice {
    fn id(&self) -> String {
        String::from("niri-agent")
    }

    fn name(&self) -> String {
        String::from("niri agent")
    }

    fn has_capability(&self, capability: DeviceCapability) -> bool {
        matches!(
            capability,
            DeviceCapability::Keyboard | DeviceCapability::Pointer
        )
    }

    fn usb_id(&self) -> Option<(u32, u32)> {
        None
    }

    fn syspath(&self) -> Option<PathBuf> {
        None
    }
}

impl NiriInputDevice for AgentDevice {
    fn output(&self, _state: &State) -> Option<Output> {
        None
    }
}

macro_rules! event {
    ($($ty:ty),*) => {$(
        impl Event<AgentInput> for $ty {
            fn time(&self) -> InputTime {
                self.0
            }

            fn device(&self) -> AgentDevice {
                AgentDevice
            }
        }
    )*};
}
event!(Key, Motion, Button, Scroll);

impl KeyboardKeyEvent<AgentInput> for Key {
    fn key_code(&self) -> Keycode {
        self.1
    }

    fn state(&self) -> KeyState {
        self.2
    }

    fn count(&self) -> u32 {
        1
    }
}

impl PointerMotionEvent<AgentInput> for Motion {
    fn delta_x(&self) -> f64 {
        self.1.x
    }

    fn delta_y(&self) -> f64 {
        self.1.y
    }

    fn delta_x_unaccel(&self) -> f64 {
        self.1.x
    }

    fn delta_y_unaccel(&self) -> f64 {
        self.1.y
    }
}

impl PointerButtonEvent<AgentInput> for Button {
    fn button_code(&self) -> u32 {
        self.1
    }

    fn state(&self) -> ButtonState {
        self.2
    }
}

impl PointerAxisEvent<AgentInput> for Scroll {
    fn amount(&self, axis: Axis) -> Option<f64> {
        let value = match axis {
            Axis::Horizontal => self.1,
            Axis::Vertical => self.2,
        };
        (value != 0.).then_some(value)
    }

    fn amount_v120(&self, axis: Axis) -> Option<f64> {
        self.amount(axis)
            .map(|value| value / super::WHEEL_STEP * 120.)
    }

    fn source(&self) -> AxisSource {
        AxisSource::Wheel
    }

    fn relative_direction(&self, _axis: Axis) -> AxisRelativeDirection {
        AxisRelativeDirection::Identical
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn motion(dx: f64) -> InputEvent<AgentInput> {
        InputEvent::PointerMotion {
            event: Motion(InputTime::now(), Point::from((dx, 0.))),
        }
    }

    fn key(state: KeyState) -> InputEvent<AgentInput> {
        InputEvent::Keyboard {
            event: Key(InputTime::now(), Keycode::new(38), state),
        }
    }

    #[test]
    fn nudged_mouse_is_not_the_user() {
        let mut input = UserInput::default();
        assert!(!input.note(&motion(3.)));
        assert!(!input.note(&motion(-3.)));
        assert!(!input.is_active());

        // It keeps moving.
        assert!(input.note(&motion(3.)));
        assert!(input.is_active());
    }

    #[test]
    fn user_is_active_while_holding_a_key() {
        let mut input = UserInput::default();
        assert!(input.note(&key(KeyState::Pressed)));
        input.last = Instant::now().checked_sub(USER_IDLE * 2);
        assert!(input.is_active());

        assert!(input.note(&key(KeyState::Released)));
        assert!(input.is_active());
        input.last = Instant::now().checked_sub(USER_IDLE * 2);
        assert!(!input.is_active());
    }
}

//! Carrying out agent actions as steps over time.
//!
//! Even a click takes a while: the app has to take in the pointer entering its window, and games
//! that look at the buttons once per frame only notice a button that stays down for some time. So
//! an action turns into a list of steps, and other actions wait until it's done.

use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

use async_channel::Sender;
use niri_ipc::agent::{AgentAction, AgentButton, AgentTarget};
use niri_ipc::Reply;
use smithay::backend::input::{ButtonState, KeyState};
use smithay::input::keyboard::{Keycode, Keysym};
use smithay::output::Output;
use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::reexports::wayland_server::Resource as _;
use smithay::utils::{Logical, Point};

use super::keys::{key_combination, KeyPress, SavedKeymap, TextRun};
use super::receipt::{Snapshot, Wait};
use super::{button_code, is_x11_surface, Device, Target, ENTER_DELAY, POPUP_SETTLE};
use crate::niri::State;

/// How long to wait for the user to stop using their mouse and keyboard.
const USER_WAIT: Duration = Duration::from_secs(5);

/// How long to wait for a window to come into view.
const VIEW_WAIT: Duration = Duration::from_secs(2);

/// How often to look again while waiting.
const POLL: Duration = Duration::from_millis(16);

/// How long after the focus moved to an X11 window it takes keys.
///
/// The focus goes to X11 windows in a roundabout way: xwayland-satellite asks the X server to move
/// it, in response to the Wayland focus.
const X11_FOCUS_DELAY: Duration = Duration::from_millis(150);

/// How long X11 apps get to take in a new keymap, before keys that need it and before it goes away.
///
/// X11 apps look keys up in whatever the X server's keymap is by the time they handle them.
const X11_KEYMAP_DELAY: Duration = Duration::from_millis(250);

/// How long X11 apps take to handle each key, on top of [`X11_KEYMAP_DELAY`].
const X11_KEY_TIME: Duration = Duration::from_millis(10);

/// The same for the user's apps, where every key also makes a round trip through their input
/// method, if they use one.
///
/// Games only get to a key every frame or two then. If the keymap changes back too soon, the input
/// method takes the last keys for its own, so this leaves room for a busy computer: there, a game
/// at 30 FPS took up to 70 ms per key.
const X11_USER_KEYMAP_DELAY: Duration = Duration::from_millis(500);
const X11_USER_KEY_TIME: Duration = Duration::from_millis(100);

/// Time between the clicks of a double click.
const CLICK_GAP: Duration = Duration::from_millis(60);

/// Longest single motion when moving by a distance, and time between them. Games clamp motions that
/// are too fast for a hand.
const MOVE_STEP: f64 = 40.;
const MOVE_INTERVAL: Duration = Duration::from_millis(8);

/// Longest time that keys and buttons can be held.
const MAX_HOLD: Duration = Duration::from_secs(30);

/// What an action acts on.
#[derive(Clone, PartialEq)]
pub(super) enum Subject {
    Window(u64),
    Output(Output),
}

impl fmt::Display for Subject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Subject::Window(id) => write!(f, "window {id}"),
            Subject::Output(output) => write!(f, "output {}", output.name()),
        }
    }
}

pub(super) enum Step {
    /// Wait until the user doesn't use their mouse and keyboard.
    WaitForUser,
    /// Bring the window into view and focus it.
    Reveal,
    /// Wait until the window has arrived in view.
    WaitForView,
    /// Move the pointer to a point, and get ready to press a button there.
    MoveTo {
        pos: Point<f64, Logical>,
        press: bool,
    },
    MoveBy(Point<f64, Logical>),
    /// Give the window the keyboard focus.
    Focus,
    Button {
        button: AgentButton,
        state: ButtonState,
        /// Leave the button this way after the action.
        keep: bool,
    },
    Scroll {
        dx: f64,
        dy: f64,
    },
    Key(Keycode, KeyState),
    /// Type text through a temporary keymap, all at once.
    Type(Vec<Keysym>),
    /// Type text with keys that the keymap has.
    Press(Vec<KeyPress>),
    /// Press a key without a meaning, which makes X11 apps take note of a new keymap.
    PressNothing,
    /// Switch to a keymap with these symbols, type them, and switch back.
    SwapKeymap(Vec<Keysym>),
    RestoreKeymap,
    Wait(Duration),
}

/// How to go on after a step.
enum Next {
    /// Right away.
    Now,
    /// After some time.
    After(Duration),
    /// With the same step again, unless it has taken too long.
    Again { limit: Duration, err: String },
}

/// Something an action holds down.
#[derive(Clone, Copy, PartialEq)]
enum Held {
    Button(AgentButton),
    Key(Keycode),
}

/// An action being carried out.
pub(super) struct Script {
    id: u64,
    /// Whether to use the user's own devices.
    pub user: bool,
    subject: Subject,
    target: Option<Target>,
    steps: VecDeque<Step>,
    /// When the current step was first tried.
    step_since: Option<Instant>,
    held: Vec<Held>,
    pub saved_keymap: Option<SavedKeymap>,
    before: Option<Snapshot>,
    reply: Sender<Reply>,
}

#[derive(Default)]
pub(super) struct Scripts {
    /// The action being carried out; it's away while one of its steps runs.
    current: Option<Script>,
    /// Actions that wait for it to finish.
    queue: VecDeque<(AgentAction, Sender<Reply>)>,
    next_id: u64,
}

impl State {
    /// Starts an input action, or lets it wait for the one before it.
    pub(super) fn agent_input_action(&mut self, action: AgentAction, reply: Sender<Reply>) {
        let scripts = &mut self.agent().scripts;
        if scripts.current.is_some() {
            scripts.queue.push_back((action, reply));
            return;
        }

        match self.agent_script(action, reply.clone()) {
            Ok(script) => {
                let id = script.id;
                self.agent().scripts.current = Some(script);
                self.agent_run_script(id);
            }
            Err(err) => {
                let _ = reply.try_send(Err(err));
            }
        }
    }

    /// Turns an action into steps.
    fn agent_script(
        &mut self,
        action: AgentAction,
        reply: Sender<Reply>,
    ) -> Result<Script, String> {
        let (target, device) = match &action {
            AgentAction::Move { target, .. }
            | AgentAction::MoveBy { target, .. }
            | AgentAction::Click { target, .. }
            | AgentAction::Button { target, .. }
            | AgentAction::Scroll { target, .. } => (target, Device::Pointer),
            AgentAction::Key { target, .. } | AgentAction::Type { target, .. } => {
                (target, Device::Keyboard)
            }
            AgentAction::Launch { .. } | AgentAction::Capture { .. } | AgentAction::Info { .. } => {
                unreachable!()
            }
        };
        let AgentTarget { id, output, user } = target.clone();

        if !user {
            self.agent_check_takeover()?;
        }
        let (subject, target) = match (id, output) {
            (Some(id), None) => {
                let device = (!user).then_some(device);
                (Subject::Window(id), Some(self.agent_target(id, device)?))
            }
            (Some(_), Some(_)) => return Err(String::from("give either a window or an output")),
            _ if !user => {
                return Err(String::from(
                    "the agent seat only acts on windows: give the id of one",
                ))
            }
            (None, Some(name)) => (Subject::Output(self.agent_output(&name)?), None),
            // Keys go wherever the focus is.
            (None, None) if matches!(device, Device::Keyboard) => {
                let output = self.niri.layout.active_output().cloned();
                let output = output.ok_or_else(|| String::from("there are no outputs"))?;
                (Subject::Output(output), None)
            }
            (None, None) => return Err(String::from("give a window or an output to act on")),
        };
        if user {
            self.agent_check_user(target.as_ref())?;
        }

        let x11 = match &target {
            Some(target) => is_x11_surface(&target.toplevel),
            None => {
                let focus = self.niri.seat.get_keyboard().unwrap().current_focus();
                focus.is_some_and(|surface| is_x11_surface(&surface))
            }
        };

        let mut steps = VecDeque::new();
        if user {
            steps.push_back(Step::WaitForUser);
            if target.is_some() {
                steps.push_back(Step::Reveal);
                steps.push_back(Step::WaitForView);
            }
        }

        let hold_for = |ms| Step::Wait(Duration::from_millis(ms).min(MAX_HOLD));
        match action {
            AgentAction::Move { x, y, .. } => steps.push_back(Step::MoveTo {
                pos: Point::from((x, y)),
                press: false,
            }),
            AgentAction::MoveBy { dx, dy, .. } => {
                let count = (dx.hypot(dy) / MOVE_STEP).ceil().clamp(1., 250.);
                for _ in 0..count as usize {
                    steps.push_back(Step::MoveBy(Point::from((dx / count, dy / count))));
                    steps.push_back(Step::Wait(MOVE_INTERVAL));
                }
            }
            AgentAction::Click {
                x,
                y,
                button,
                count,
                hold,
                ..
            } => {
                steps.push_back(Step::MoveTo {
                    pos: Point::from((x, y)),
                    press: true,
                });
                for n in 0..count.max(1) {
                    if n > 0 {
                        steps.push_back(Step::Wait(CLICK_GAP));
                    }
                    for state in [ButtonState::Pressed, ButtonState::Released] {
                        steps.push_back(Step::Button {
                            button,
                            state,
                            keep: false,
                        });
                        if state == ButtonState::Pressed {
                            steps.push_back(hold_for(hold));
                        }
                    }
                }
            }
            AgentAction::Button {
                x,
                y,
                button,
                pressed,
                ..
            } => {
                let state = if pressed {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                };
                steps.push_back(Step::MoveTo {
                    pos: Point::from((x, y)),
                    press: pressed,
                });
                steps.push_back(Step::Button {
                    button,
                    state,
                    keep: true,
                });
            }
            AgentAction::Scroll { x, y, dx, dy, .. } => {
                steps.push_back(Step::MoveTo {
                    pos: Point::from((x, y)),
                    press: false,
                });
                steps.push_back(Step::Scroll { dx, dy });
            }
            AgentAction::Key { keys, hold, .. } => {
                let keyboard = self.agent_keyboard(user);
                let codes = key_combination(&keyboard, &keys)?;
                steps.push_back(Step::Focus);
                steps.extend(codes.iter().map(|code| Step::Key(*code, KeyState::Pressed)));
                steps.push_back(hold_for(hold));
                let released = codes.iter().rev();
                steps.extend(released.map(|code| Step::Key(*code, KeyState::Released)));
            }
            AgentAction::Type { text, .. } => {
                steps.push_back(Step::Focus);
                let runs = self.agent_text_runs(user, &text, x11);
                if x11 && runs.iter().any(|run| matches!(run, TextRun::Keymap(_))) {
                    // Without a key before it, an app that just started misses the first change.
                    steps.push_back(Step::PressNothing);
                    steps.push_back(Step::Wait(X11_FOCUS_DELAY));
                }
                for run in runs {
                    steps.push_back(match run {
                        TextRun::Keymap(syms) if x11 => Step::SwapKeymap(syms),
                        TextRun::Keymap(syms) => Step::Type(syms),
                        TextRun::Keys(presses) => Step::Press(presses),
                    });
                }
            }
            AgentAction::Launch { .. } | AgentAction::Capture { .. } | AgentAction::Info { .. } => {
                unreachable!()
            }
        }

        // The user's windows act on their input as usual, and may focus what they open.
        if let Some(client) = target
            .as_ref()
            .filter(|_| !user)
            .and_then(|target| target.client())
        {
            let agent = self.agent();
            agent.recent_clients.retain(|(c, _)| *c != client);
            agent.recent_clients.push((client, Instant::now()));
        }

        let before = self.agent_snapshot(&subject);
        let scripts = &mut self.agent().scripts;
        let id = scripts.next_id;
        scripts.next_id += 1;
        Ok(Script {
            id,
            user,
            subject,
            target,
            steps,
            step_since: None,
            held: Vec::new(),
            saved_keymap: None,
            before,
            reply,
        })
    }

    /// Runs the steps of the script that are due.
    fn agent_run_script(&mut self, id: u64) {
        loop {
            // The user may have ended the script in the meantime.
            let current = &mut self.agent().scripts.current;
            let Some(mut script) = current.take_if(|script| script.id == id) else {
                return;
            };

            let Some(step) = script.steps.pop_front() else {
                self.agent_finish_script(script);
                return;
            };

            match self.agent_step(&mut script, step) {
                Ok(next) => {
                    self.agent().scripts.current = Some(script);
                    if let Some(delay) = next {
                        self.agent_run_script_after(id, delay);
                        return;
                    }
                }
                Err(err) => {
                    self.agent_abort_script(script, err);
                    return;
                }
            }
        }
    }

    fn agent_run_script_after(&mut self, id: u64, delay: Duration) {
        self.niri
            .event_loop
            .insert_source(Timer::from_duration(delay), move |_, _, state| {
                state.agent_run_script(id);
                TimeoutAction::Drop
            })
            .unwrap();
    }

    /// Runs a step, and returns how long to wait before the next one.
    fn agent_step(&mut self, script: &mut Script, step: Step) -> Result<Option<Duration>, String> {
        // The state may have changed since the last step.
        if script.user {
            self.agent_check_user(script.target.as_ref())?;
        } else {
            self.agent_check_takeover()?;
        }

        match self.agent_try_step(script, &step)? {
            Next::Now => {
                script.step_since = None;
                Ok(None)
            }
            Next::After(delay) => {
                script.step_since = None;
                Ok(Some(delay))
            }
            Next::Again { limit, err } => {
                let since = *script.step_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= limit {
                    return Err(err);
                }
                script.steps.push_front(step);
                Ok(Some(POLL))
            }
        }
    }

    fn agent_try_step(&mut self, script: &mut Script, step: &Step) -> Result<Next, String> {
        let user = script.user;
        let target = script.target.as_ref();

        match step {
            Step::Wait(duration) => return Ok(Next::After(*duration)),
            Step::WaitForUser => {
                let input = &self.agent().user_input;
                if !input.is_dragging() && input.is_active() {
                    return Ok(Next::Again {
                        limit: USER_WAIT,
                        err: String::from(
                            "the user is using the mouse or keyboard; try again when they are done",
                        ),
                    });
                }
            }
            Step::Reveal => {
                // Dragging can go on across windows.
                if !self.agent().user_input.is_dragging() {
                    self.agent_reveal(target.unwrap());
                }
            }
            Step::WaitForView => {
                if !self.agent_is_in_view(target.unwrap()) {
                    return Ok(Next::Again {
                        limit: VIEW_WAIT,
                        err: format!("{} did not come into view", script.subject),
                    });
                }
            }
            Step::MoveTo { pos, press } if user => {
                if self.agent_user_pointer_locked(target)? {
                    if *press {
                        // Games take clicks wherever the pointer is.
                        return Ok(Next::Now);
                    }
                    return Err(locked(&script.subject));
                }
                let global = self.agent_user_point(&script.subject, target, *pos)?;
                self.agent_user_move_to(global)?;
                if *press {
                    return Ok(Next::After(ENTER_DELAY));
                }
            }
            Step::MoveTo { pos, press } => {
                let target = target.unwrap();
                if self.agent_pointer_locked(target) {
                    if *press {
                        return Ok(Next::Now);
                    }
                    return Err(locked(&script.subject));
                }

                let entered = self.agent_pointer_move(target, *pos);
                // A click also moves the keyboard focus. Do that now rather than together with the
                // press.
                let focused = *press && self.agent_focus(target);
                if !press {
                    return Ok(Next::Now);
                }

                // GTK 3 drops a button press that comes in the same batch as the second seat's
                // pointer entering one of its windows, or its keyboard focus arriving, as with the
                // first click in a dialog that just opened. Give the client a moment, then move
                // again in place so that the press comes with a motion like a normal click.
                let mut delay = (entered || focused).then_some(ENTER_DELAY);
                if focused && is_x11_surface(&target.toplevel) {
                    delay = Some(X11_FOCUS_DELAY);
                }
                // A click in a menu that just opened needs to wait until the menu takes clicks.
                if self.agent_popup_grab_on(&target.toplevel) {
                    let since = self.agent().popup_grab_since.elapsed();
                    if let Some(left) = POPUP_SETTLE.checked_sub(since) {
                        delay = Some(delay.map_or(left, |d| d.max(left)));
                    }
                }
                if let Some(delay) = delay {
                    script.steps.push_front(Step::MoveTo {
                        pos: *pos,
                        press: false,
                    });
                    return Ok(Next::After(delay));
                }
            }
            Step::MoveBy(delta) if user => {
                if target.is_some_and(|target| !self.agent_user_pointer_is_in(target)) {
                    return Err(outside(&script.subject));
                }
                self.agent_user_move_by(*delta);
            }
            Step::MoveBy(delta) => {
                if !self.agent_pointer_move_by(target.unwrap(), *delta) {
                    return Err(outside(&script.subject));
                }
            }
            // Revealing the window has focused it.
            Step::Focus if user => (),
            Step::Focus => {
                let target = target.unwrap();
                if self.agent_focus(target) {
                    let x11 = is_x11_surface(&target.toplevel);
                    let delay = if x11 { X11_FOCUS_DELAY } else { ENTER_DELAY };
                    return Ok(Next::After(delay));
                }
            }
            Step::Button {
                button,
                state,
                keep,
            } => {
                if !keep {
                    script.held.retain(|held| *held != Held::Button(*button));
                    if *state == ButtonState::Pressed {
                        script.held.push(Held::Button(*button));
                    }
                }
                match (user, keep) {
                    (true, true) => self.agent_user_drag(button_code(*button), *state)?,
                    (true, false) => self.agent_user_button_event(button_code(*button), *state),
                    (false, _) => self.agent_button(target.unwrap(), *button, *state),
                }
            }
            Step::Scroll { dx, dy } if user => self.agent_user_scroll(*dx, *dy),
            Step::Scroll { dx, dy } => self.agent_scroll(*dx, *dy),
            Step::Key(code, state) => {
                script.held.retain(|held| *held != Held::Key(*code));
                if *state == KeyState::Pressed {
                    script.held.push(Held::Key(*code));
                }
                self.agent_key_event(user, *code, *state);
            }
            Step::Type(syms) => self.agent_type(user, syms),
            Step::Press(presses) => {
                self.agent_press(user, presses);
                let changes_keymap =
                    |step: &Step| matches!(step, Step::SwapKeymap(_) | Step::RestoreKeymap);
                if script.steps.front().is_some_and(changes_keymap) {
                    let (delay, time) = if user {
                        (X11_USER_KEYMAP_DELAY, X11_USER_KEY_TIME)
                    } else {
                        (X11_KEYMAP_DELAY, X11_KEY_TIME)
                    };
                    let time = time.saturating_mul(presses.len() as u32);
                    return Ok(Next::After(delay + time));
                }
            }
            Step::PressNothing => self.agent_press_nothing(user),
            Step::SwapKeymap(syms) => {
                // As much text as fits on the keymap's free keys, and the rest afterwards.
                let (saved, presses, rest) = self.agent_swap_keymap(user, syms, true)?;
                script.saved_keymap = Some(saved);
                if !rest.is_empty() {
                    script.steps.push_front(Step::SwapKeymap(rest));
                }
                script.steps.push_front(Step::RestoreKeymap);
                script.steps.push_front(Step::Press(presses));
                return Ok(Next::After(X11_KEYMAP_DELAY));
            }
            Step::RestoreKeymap => {
                if let Some(saved) = script.saved_keymap.take() {
                    self.agent_restore_keymap(user, saved);
                }
                if !script.steps.is_empty() {
                    return Ok(Next::After(X11_KEYMAP_DELAY));
                }
            }
        }
        Ok(Next::Now)
    }

    /// Replies with a receipt once the target settles, and goes on with the next action.
    fn agent_finish_script(&mut self, script: Script) {
        let wait = Wait::Receipt {
            before: script.before,
            user: script.user,
            reply: script.reply.clone(),
        };
        if let Err(err) = self.agent_wait(script.subject, wait) {
            let _ = script.reply.try_send(Err(err));
        }
        self.agent_next_script();
    }

    fn agent_abort_script(&mut self, mut script: Script, err: String) {
        for held in std::mem::take(&mut script.held).into_iter().rev() {
            match held {
                Held::Button(button) if script.user => {
                    self.agent_user_button_event(button_code(button), ButtonState::Released);
                }
                Held::Button(button) => {
                    let target = script.target.as_ref().unwrap();
                    self.agent_button(target, button, ButtonState::Released);
                }
                Held::Key(code) => self.agent_key_event(script.user, code, KeyState::Released),
            }
        }
        if let Some(saved) = script.saved_keymap.take() {
            self.agent_restore_keymap(script.user, saved);
        }

        let _ = script.reply.try_send(Err(err));
        self.agent_next_script();
    }

    /// Ends the current action if it uses the user's devices, as the user is using them.
    pub(super) fn agent_interrupt_user_script(&mut self) {
        let current = &mut self.agent().scripts.current;
        // One that hasn't started yet goes on waiting for the user.
        let started = |script: &Script| !matches!(script.steps.front(), Some(Step::WaitForUser));
        if let Some(script) = current.take_if(|script| script.user && started(script)) {
            let err = String::from(
                "the user used the mouse or keyboard, so the action stopped before it was done",
            );
            self.agent_abort_script(script, err);
        }
    }

    fn agent_next_script(&mut self) {
        // From the event loop, so that it doesn't start in the middle of handling an event.
        self.niri.event_loop.insert_idle(|state| {
            while state.agent().scripts.current.is_none() {
                let Some((action, reply)) = state.agent().scripts.queue.pop_front() else {
                    break;
                };
                // The program may have given up waiting.
                if !reply.is_closed() {
                    state.agent_input_action(action, reply);
                }
            }
        });
    }
}

impl Target {
    fn client(&self) -> Option<smithay::reexports::wayland_server::backend::ClientId> {
        self.toplevel.client().map(|client| client.id())
    }
}

fn locked(subject: &Subject) -> String {
    format!("{subject} has locked the pointer in place, as games do for the camera; use move-by")
}

fn outside(subject: &Subject) -> String {
    format!("the pointer is not in {subject}; move it there first")
}
